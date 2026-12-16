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

# Native build scripts use the launcher-managed interpreter. Inherited Python path overrides from
# a user shell must not redirect its imports.
export PYTHONNOUSERSITE=1
unset PYTHONHOME PYTHONPATH PYTHONSTARTUP PYTHONUSERBASE

_parallel_lib="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/parallel_jobs.sh"
if [[ -f "$_parallel_lib" ]]; then
  # shellcheck source=parallel_jobs.sh
  source "$_parallel_lib"
fi
unset _parallel_lib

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

# ---- deterministic host tool and media package discovery -----------------------------------
# The launcher doctor applies the same discovery rules. Explicit user values stay first:
# HOME or PATH based tools win over a Homebrew prefix, and PKG_CONFIG/PKG_CONFIG_PATH/HOMEBREW_PREFIX
# are honoured when set. A supported Homebrew prefix is used only when the system pkg-config
# cannot resolve the media packages, or when its installed files are what pkg-config already
# resolves.

NXRT_HOST_HOMEBREW_PREFIX=""
NXRT_HOST_PKG_CONFIG_DIRS=()
NXRT_HOST_HOMEBREW_REJECTED=()
NXRT_HOST_PKG_CONFIG=""
NXRT_HOST_PKG_CONFIG_ERROR=""
NXRT_HOST_PKG_CONFIG_PATH=""
NXRT_HOST_USES_HOMEBREW=0
NXRT_HOST_LIB_DIRS=()
NXRT_HOST_INCLUDE_DIRS=()
NXRT_HOST_MEDIA_LDFLAGS=()
NXRT_HOST_MEDIA_INCLUDES=()
NXRT_HOST_MISSING_PACKAGES=()
NXRT_HOST_ENV_READY=0

nxrt_host_machine() {
  case "$(uname -m 2>/dev/null || true)" in
    x86_64|amd64) printf '62\n' ;;
    aarch64|arm64) printf '183\n' ;;
    *) return 1 ;;
  esac
}

# 0: valid host ELF, 1: ELF of another class/machine with a reason on stdout, 2: not ELF.
nxrt_host_elf_problem() {
  local file="$1" out bytes=() machine lo hi found
  [[ -f "$file" ]] || return 2
  out="$(od -An -v -tu1 -N 20 -- "$file" 2>/dev/null)" || return 2
  bytes=($out)
  ((${#bytes[@]} >= 20)) || return 2
  ((bytes[0] == 127 && bytes[1] == 69 && bytes[2] == 76 && bytes[3] == 70)) || return 2
  if ((bytes[4] != 2)); then
    printf '32-bit ELF, expected 64-bit\n'
    return 1
  fi
  if ((bytes[5] != 1)); then
    printf 'big-endian ELF, expected little-endian\n'
    return 1
  fi
  machine="$(nxrt_host_machine)" || {
    printf 'unsupported host architecture\n'
    return 1
  }
  lo=$((machine & 255))
  hi=$(((machine >> 8) & 255))
  found=$((bytes[18] + bytes[19] * 256))
  if ((found != machine)); then
    printf 'ELF machine %d, expected %d\n' "$found" "$machine"
    return 1
  fi
  return 0
}

nxrt_host_homebrew_candidates() {
  if [[ -n "${HOMEBREW_PREFIX:-}" ]]; then
    printf '%s\n' "$HOMEBREW_PREFIX"
    return 0
  fi
  printf '/%s/%s/%s\n' home linuxbrew .linuxbrew
  printf '/%s/%s/%s/%s\n' var home linuxbrew .linuxbrew
  if [[ -n "${HOME:-}" ]]; then
    printf '%s\n' "$HOME/.linuxbrew"
  fi
}

nxrt_host_find_executable() {
  local value="$1" candidate
  if [[ "$value" == */* ]]; then
    [[ -f "$value" && -x "$value" ]] || return 1
    printf '%s\n' "$value"
    return 0
  fi
  candidate="$(command -v -- "$value" 2>/dev/null || true)"
  [[ -n "$candidate" && -x "$candidate" ]] || return 1
  printf '%s\n' "$candidate"
}

nxrt_host_pkg_exists() {
  local package="$1" pc_path="$2"
  [[ -n "$NXRT_HOST_PKG_CONFIG" ]] || return 1
  if [[ -n "$pc_path" ]]; then
    env PKG_CONFIG_PATH="$pc_path" "$NXRT_HOST_PKG_CONFIG" --exists "$package" >/dev/null 2>&1
  else
    env -u PKG_CONFIG_PATH "$NXRT_HOST_PKG_CONFIG" --exists "$package" >/dev/null 2>&1
  fi
}

nxrt_host_pc_variable() {
  local package="$1" variable="$2" pc_path="$3"
  [[ -n "$NXRT_HOST_PKG_CONFIG" ]] || return 1
  if [[ -n "$pc_path" ]]; then
    env PKG_CONFIG_PATH="$pc_path" "$NXRT_HOST_PKG_CONFIG" "--variable=$variable" "$package" 2>/dev/null
  else
    env -u PKG_CONFIG_PATH "$NXRT_HOST_PKG_CONFIG" "--variable=$variable" "$package" 2>/dev/null
  fi
}

nxrt_host_path_under_prefix() {
  local path="$1" prefix="$2" prefix_real="$3" real
  real="$(readlink -f -- "$path" 2>/dev/null || printf '%s' "$path")"
  [[ "$path" == "$prefix" || "$path" == "$prefix/"* || "$real" == "$prefix_real" || "$real" == "$prefix_real/"* ]]
}

nxrt_host_path_append() {
  local dir="$1"
  [[ -d "$dir" ]] || return 0
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) PATH="${PATH:+$PATH:}$dir" ;;
  esac
}

nxrt_host_env_init() {
  [[ "$NXRT_HOST_ENV_READY" == 1 ]] && return 0
  NXRT_HOST_ENV_READY=1
  local root explicit=0 ref="" problem="" reason="" found_elf=0
  local cand_dir existing seen="|" prefix_real=""
  local resolved rc entry candidate duplicate lib libdir incdir orig_pc effective_pc d is_missing
  local -a candidates=() pkg_dirs=() refs=()
  while IFS= read -r root; do
    [[ -n "$root" ]] || continue
    case "$seen" in *"|$root|"*) continue ;; esac
    seen="${seen}${root}|"
    if [[ -n "${HOMEBREW_PREFIX:-}" ]]; then explicit=1; else explicit=0; fi
    candidates+=("$explicit|$root")
  done < <(nxrt_host_homebrew_candidates)

  for entry in "${candidates[@]}"; do
    explicit="${entry%%|*}"
    root="${entry#*|}"
    if [[ ! -d "$root" ]]; then
      if [[ "$explicit" == 1 ]]; then
        NXRT_HOST_HOMEBREW_REJECTED+=("$root (does not exist or is not a directory)")
      fi
      continue
    fi
    pkg_dirs=()
    for cand_dir in \
      "$root/lib/pkgconfig" "$root/lib64/pkgconfig" "$root/share/pkgconfig" \
      "$root/opt/opus/lib/pkgconfig" "$root/opt/libvpx/lib/pkgconfig" \
      "$root/opt/libvorbis/lib/pkgconfig" "$root/opt/libogg/lib/pkgconfig" \
      "$root/opt/dav1d/lib/pkgconfig"; do
      [[ -d "$cand_dir" ]] || continue
      duplicate=0
      for existing in "${pkg_dirs[@]:-}"; do
        [[ "$existing" == "$cand_dir" ]] && duplicate=1 && break
      done
      ((duplicate)) || pkg_dirs+=("$cand_dir")
    done
    if ((${#pkg_dirs[@]} == 0)); then
      reason="no pkg-config directory found (looked for lib/pkgconfig, share/pkgconfig and opt/<formula>/lib/pkgconfig)"
      NXRT_HOST_HOMEBREW_REJECTED+=("$root ($reason)")
      if [[ "$explicit" == 1 ]]; then break; fi
      continue
    fi
    refs=(
      "$root/bin/pkg-config" "$root/bin/pkgconf" "$root/bin/cmake" "$root/bin/ninja" "$root/bin/clang++"
      "$root/lib/libopus.so" "$root/lib/libvpx.so" "$root/lib/libvorbis.so" "$root/lib/libogg.so" "$root/lib/libdav1d.so"
      "$root/opt/opus/lib/libopus.so" "$root/opt/libvpx/lib/libvpx.so" "$root/opt/libvorbis/lib/libvorbis.so"
      "$root/opt/libogg/lib/libogg.so" "$root/opt/dav1d/lib/libdav1d.so"
    )
    found_elf=0
    ref=""
    problem=""
    reason=""
    for candidate in "${refs[@]}"; do
      [[ -f "$candidate" ]] || continue
      if problem="$(nxrt_host_elf_problem "$candidate")"; then
        found_elf=1
        ref="$candidate"
        break
      else
        rc=$?
        if ((rc == 1)); then
          reason="$candidate is not a usable host ELF: $problem"
          break
        fi
      fi
    done
    if [[ -n "$reason" ]]; then
      NXRT_HOST_HOMEBREW_REJECTED+=("$root ($reason)")
      if [[ "$explicit" == 1 ]]; then break; fi
      continue
    fi
    if [[ "$found_elf" != 1 ]]; then
      reason="no ELF executable or shared library found to validate the prefix architecture"
      NXRT_HOST_HOMEBREW_REJECTED+=("$root ($reason)")
      if [[ "$explicit" == 1 ]]; then break; fi
      continue
    fi
    NXRT_HOST_HOMEBREW_PREFIX="$root"
    NXRT_HOST_PKG_CONFIG_DIRS=("${pkg_dirs[@]}")
    break
  done

  if [[ -n "$NXRT_HOST_HOMEBREW_PREFIX" ]]; then
    nxrt_host_path_append "$NXRT_HOST_HOMEBREW_PREFIX/bin"
    nxrt_host_path_append "$NXRT_HOST_HOMEBREW_PREFIX/sbin"
    export PATH
  fi

  if [[ -n "${PKG_CONFIG:-}" ]]; then
    if resolved="$(nxrt_host_find_executable "$PKG_CONFIG")"; then
      NXRT_HOST_PKG_CONFIG="$resolved"
    else
      NXRT_HOST_PKG_CONFIG=""
      NXRT_HOST_PKG_CONFIG_ERROR="PKG_CONFIG=$PKG_CONFIG is not an executable on PATH"
    fi
  else
    resolved="$(nxrt_host_find_executable pkg-config || true)"
    if [[ -z "$resolved" ]]; then
      resolved="$(nxrt_host_find_executable pkgconf || true)"
    fi
    NXRT_HOST_PKG_CONFIG="$resolved"
  fi

  orig_pc="${PKG_CONFIG_PATH:-}"
  local base_pc="" old_ifs="$IFS"
  if [[ -n "$orig_pc" ]]; then
    IFS=:
    for d in $orig_pc; do
      [[ -n "$d" ]] || continue
      case ":$base_pc:" in
        *":$d:"*) ;;
        *) base_pc="${base_pc:+$base_pc:}$d" ;;
      esac
    done
    IFS="$old_ifs"
  fi
  local -a missing=() still=()
  if [[ -n "$NXRT_HOST_PKG_CONFIG" ]]; then
    for lib in opus vpx vorbis ogg dav1d; do
      nxrt_host_pkg_exists "$lib" "$base_pc" || missing+=("$lib")
    done
  else
    missing=(opus vpx vorbis ogg dav1d)
  fi

  effective_pc="$base_pc"
  if ((${#missing[@]} > 0)) && [[ -n "$NXRT_HOST_HOMEBREW_PREFIX" ]] && [[ -n "$NXRT_HOST_PKG_CONFIG" ]]; then
    candidate="$base_pc"
    for d in "${NXRT_HOST_PKG_CONFIG_DIRS[@]}"; do
      case ":$candidate:" in
        *":$d:"*) ;;
        *) candidate="${candidate:+$candidate:}$d" ;;
      esac
    done
    if [[ "$candidate" != "$orig_pc" ]]; then
      still=()
      for lib in opus vpx vorbis ogg dav1d; do
        nxrt_host_pkg_exists "$lib" "$candidate" || still+=("$lib")
      done
      effective_pc="$candidate"
      if ((${#still[@]} > 0)); then
        missing=("${still[@]}")
      else
        missing=()
      fi
    fi
  fi
  NXRT_HOST_PKG_CONFIG_PATH="$effective_pc"
  NXRT_HOST_MISSING_PACKAGES=()
  if ((${#missing[@]} > 0)); then
    NXRT_HOST_MISSING_PACKAGES=("${missing[@]}")
  fi
  if [[ -n "$effective_pc" && "$effective_pc" != "$orig_pc" ]]; then
    export PKG_CONFIG_PATH="$effective_pc"
  elif [[ -z "$effective_pc" && -n "$orig_pc" ]]; then
    unset PKG_CONFIG_PATH
  fi

  NXRT_HOST_USES_HOMEBREW=0
  NXRT_HOST_LIB_DIRS=()
  NXRT_HOST_INCLUDE_DIRS=()
  if [[ -n "$NXRT_HOST_HOMEBREW_PREFIX" && -n "$NXRT_HOST_PKG_CONFIG" ]]; then
    prefix_real="$(readlink -f -- "$NXRT_HOST_HOMEBREW_PREFIX" 2>/dev/null || printf '%s' "$NXRT_HOST_HOMEBREW_PREFIX")"
    for lib in opus vpx vorbis ogg dav1d; do
      is_missing=0
      for existing in "${NXRT_HOST_MISSING_PACKAGES[@]:-}"; do
        [[ "$existing" == "$lib" ]] && is_missing=1 && break
      done
      ((is_missing)) && continue
      libdir="$(nxrt_host_pc_variable "$lib" libdir "$effective_pc" || true)"
      incdir="$(nxrt_host_pc_variable "$lib" includedir "$effective_pc" || true)"
      if [[ -n "$libdir" ]] && nxrt_host_path_under_prefix "$libdir" "$NXRT_HOST_HOMEBREW_PREFIX" "$prefix_real"; then
        NXRT_HOST_USES_HOMEBREW=1
        if [[ -d "$libdir" ]]; then
          duplicate=0
          for existing in "${NXRT_HOST_LIB_DIRS[@]:-}"; do
            [[ "$existing" == "$libdir" ]] && duplicate=1 && break
          done
          ((duplicate)) || NXRT_HOST_LIB_DIRS+=("$libdir")
        fi
      fi
      if [[ -n "$incdir" ]] && nxrt_host_path_under_prefix "$incdir" "$NXRT_HOST_HOMEBREW_PREFIX" "$prefix_real" && [[ -d "$incdir" ]]; then
        duplicate=0
        for existing in "${NXRT_HOST_INCLUDE_DIRS[@]:-}"; do
          [[ "$existing" == "$incdir" ]] && duplicate=1 && break
        done
        ((duplicate)) || NXRT_HOST_INCLUDE_DIRS+=("$incdir")
      fi
    done
    if ((NXRT_HOST_USES_HOMEBREW)); then
      if ((${#NXRT_HOST_LIB_DIRS[@]} == 0)) && [[ -d "$NXRT_HOST_HOMEBREW_PREFIX/lib" ]]; then
        NXRT_HOST_LIB_DIRS+=("$NXRT_HOST_HOMEBREW_PREFIX/lib")
      fi
      if ((${#NXRT_HOST_INCLUDE_DIRS[@]} == 0)) && [[ -d "$NXRT_HOST_HOMEBREW_PREFIX/include" ]]; then
        NXRT_HOST_INCLUDE_DIRS+=("$NXRT_HOST_HOMEBREW_PREFIX/include")
      fi
    fi
  fi
  NXRT_HOST_MEDIA_LDFLAGS=()
  for d in "${NXRT_HOST_LIB_DIRS[@]:-}"; do
    [[ -n "$d" ]] || continue
    NXRT_HOST_MEDIA_LDFLAGS+=("-L$d" "-Wl,-rpath,$d")
  done
  NXRT_HOST_MEDIA_INCLUDES=()
  for d in "${NXRT_HOST_INCLUDE_DIRS[@]:-}"; do
    [[ -n "$d" ]] || continue
    NXRT_HOST_MEDIA_INCLUDES+=(-idirafter "$d")
  done
}

nxrt_host_env_fingerprint() {
  local prefix="${NXRT_HOST_HOMEBREW_PREFIX:-}"
  local pkg="${NXRT_HOST_PKG_CONFIG:-}"
  local pc_path="${NXRT_HOST_PKG_CONFIG_PATH:-}"
  local includes="" libs="" cc_real cxx_real
  local d
  for d in "${NXRT_HOST_INCLUDE_DIRS[@]:-}"; do includes="${includes}${includes:+:}$d"; done
  for d in "${NXRT_HOST_LIB_DIRS[@]:-}"; do libs="${libs}${libs:+:}$d"; done
  cc_real="$(command -v -- "${CC:-cc}" 2>/dev/null || printf '%s' "${CC:-cc}")"
  cxx_real="$(command -v -- "${CXX:-clang++}" 2>/dev/null || printf '%s' "${CXX:-clang++}")"
  printf 'prefix=%s\npkg-config=%s\npkg-config-path=%s\ninclude=%s\nlib=%s\ncc=%s\ncxx=%s\n' \
    "$prefix" "$pkg" "$pc_path" "$includes" "$libs" "$cc_real" "$cxx_real"
}

runtime_prereqs() {
  nxrt_host_env_init
  local missing=() tool
  for tool in cmake ninja cc ar python3 flock find xargs; do
    command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
  done
  tool="${CXX:-clang++}"
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
  if ((${#missing[@]})); then
    printf 'missing host tool(s): %s\n' "${missing[*]}" >&2
    printf 'PATH: %s\n' "$PATH" >&2
    printf 'install CMake, Ninja, binutils, util-linux, Python 3, findutils and a C/C++ compiler, then run Setup again\n' >&2
    return 2
  fi
  local missing_pkgs=()
  if [[ -n "$NXRT_HOST_PKG_CONFIG" ]]; then
    local lib
    for lib in opus vpx vorbis ogg dav1d; do
      if ! nxrt_host_pkg_exists "$lib" "$NXRT_HOST_PKG_CONFIG_PATH" >/dev/null 2>&1; then
        missing_pkgs+=("$lib")
      fi
    done
  else
    missing_pkgs+=("pkg-config")
  fi
  if ((${#missing_pkgs[@]})); then
    printf 'missing development package(s): %s\n' "${missing_pkgs[*]}" >&2
    if [[ -n "$NXRT_HOST_PKG_CONFIG_ERROR" ]]; then
      printf 'pkg-config: %s\n' "$NXRT_HOST_PKG_CONFIG_ERROR" >&2
    elif [[ -n "$NXRT_HOST_PKG_CONFIG" ]]; then
      printf 'pkg-config: %s\n' "$NXRT_HOST_PKG_CONFIG" >&2
    else
      printf 'pkg-config: not found on PATH\n' >&2
    fi
    printf 'pkg-config search path: %s\n' "${NXRT_HOST_PKG_CONFIG_PATH:-pkg-config default paths}" >&2
    if ((${#NXRT_HOST_HOMEBREW_REJECTED[@]})); then
      printf 'unusable Homebrew prefix: %s\n' "${NXRT_HOST_HOMEBREW_REJECTED[*]}" >&2
    fi
    printf 'install the dev packages (for example libopus-dev libvpx-dev libvorbis-dev libogg-dev libdav1d-dev) and run Setup again\n' >&2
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
  nxrt_host_env_init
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
  if [[ -n "$NXRT_HOST_PKG_CONFIG" ]]; then
    args+=(-DPKG_CONFIG_EXECUTABLE="$NXRT_HOST_PKG_CONFIG")
  fi
  if (( ${#NXRT_HOST_INCLUDE_DIRS[@]} > 0 )); then
    local cflags="${CFLAGS:-}" cxxflags="${CXXFLAGS:-}" include
    for include in "${NXRT_HOST_INCLUDE_DIRS[@]}"; do
      cflags="${cflags:+$cflags }-idirafter $include"
      cxxflags="${cxxflags:+$cxxflags }-idirafter $include"
    done
    args+=(-DCMAKE_C_FLAGS="$cflags" -DCMAKE_CXX_FLAGS="$cxxflags")
  fi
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
  local host_fp host_recorded host_changed=0
  host_fp="$(nxrt_host_env_fingerprint)"
  host_recorded="$(cat "$build/.nxrt-host-env" 2>/dev/null || true)"
  if [[ "$host_fp" != "$host_recorded" ]]; then host_changed=1; fi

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
  elif [[ "$host_changed" == 1 ]]; then
    echo "-- runtime: host toolchain or media package discovery changed; reconfiguring"
    runtime_configure "$build" || { exec 8>&-; return 2; }
    ngx_configured=1
  fi
  if [[ "$ngx_changed" == 1 || "$ngx_configured" == 1 ]]; then
    printf '%s\n' "$ngx_now" >"$build/.nxrt-ngx-sdk" || {
      echo "cannot record the NGX SDK state in $build/.nxrt-ngx-sdk" >&2
      exec 8>&-; return 2
    }
  fi
  if [[ "$host_changed" == 1 || "$ngx_configured" == 1 ]]; then
    printf '%s\n' "$host_fp" >"$build/.nxrt-host-env" || {
      echo "cannot record the host discovery in $build/.nxrt-host-env" >&2
      exec 8>&-; return 2
    }
  fi

  local runtime_jobs="${NXRT_EFFECTIVE_BUILD_JOBS:-}"
  if [[ ! "$runtime_jobs" =~ ^[0-9]+$ ]] || ((runtime_jobs < 1)); then
    if declare -F nxrt_resolve_jobs >/dev/null 2>&1; then
      runtime_jobs="$(nxrt_resolve_jobs runtime CMAKE_BUILD_PARALLEL_LEVEL NXRT_BUILD_JOBS XC2_AGENT_JOBS | cut -f1)"
    else
      runtime_jobs=1
    fi
  fi
  echo "-- runtime: build production archives in $build (jobs $runtime_jobs)"
  cmake --build "$build" --target nxrt_gfx nxrt -- -j "$runtime_jobs" \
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
