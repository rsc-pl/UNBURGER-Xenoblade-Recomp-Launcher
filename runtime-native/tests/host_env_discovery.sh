#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hermetic checks for the shared host tool and media package discovery.
#
# The fixtures create a synthetic Homebrew prefix and a fake pkg-config under a temporary
# directory. No host library, compiler, network or real installation is used.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." >/dev/null 2>&1 && pwd -P)"
PREPARE_LIB="$ROOT/runtime-native/targets/shared/prepare_runtime_build.sh"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/xc2-host-env-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM

TESTS=0
fail() { printf 'FAIL %s\n%s\n' "$1" "${2:-}" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }

write_elf() {
  local path="$1" machine="$2"
  mkdir -p "$(dirname "$path")"
  python3 - "$path" "$machine" <<'PY'
import sys
path, machine = sys.argv[1], int(sys.argv[2])
data = bytearray(64)
data[:4] = b"\x7fELF"
data[4] = 2
data[5] = 1
data[6] = 1
data[18:20] = machine.to_bytes(2, "little")
open(path, "wb").write(data)
PY
  chmod +x "$path"
}

make_pkg_config() {
  local root="$1" default_pc="$2"
  mkdir -p "$root/bin"
  cat >"$root/bin/pkg-config" <<EOF
#!/bin/sh
if [ "\$1" = "--exists" ]; then
  pkg="\$2"
  if [ -n "\${PKG_CONFIG_PATH:-}" ]; then dirs="\$PKG_CONFIG_PATH"; else dirs="$default_pc"; fi
  old="\$IFS"; IFS=:
  for d in \$dirs; do [ -n "\$d" ] && [ -f "\$d/\$pkg.pc" ] && exit 0; done
  IFS="\$old"; exit 1
fi
if [ "\${1#--variable=}" != "\$1" ]; then
  var="\${1#--variable=}"; pkg="\$2"
  if [ -n "\${PKG_CONFIG_PATH:-}" ]; then dirs="\$PKG_CONFIG_PATH"; else dirs="$default_pc"; fi
  old="\$IFS"; IFS=:
  for d in \$dirs; do
    if [ -n "\$d" ] && [ -f "\$d/\$pkg.pc" ]; then
      IFS="\$old"
      if [ -f "\$d/\$pkg.\$var" ]; then /bin/cat "\$d/\$pkg.\$var"; exit 0; fi
      exit 1
    fi
  done
  IFS="\$old"; exit 1
fi
exit 1
EOF
  chmod +x "$root/bin/pkg-config"
}

write_packages() { # <pc dir> <libdir> <includedir> [packages...]
  local dir="$1" libdir="$2" includedir="$3"
  shift 3
  mkdir -p "$dir"
  local package
  for package in "$@"; do
    printf 'Name: test\n' >"$dir/$package.pc"
    printf '%s\n' "$libdir" >"$dir/$package.libdir"
    printf '%s\n' "$includedir" >"$dir/$package.includedir"
  done
}

snapshot() { # <home> <path> [VAR=value ...]
  local home="$1" path="$2"
  shift 2
  env -i HOME="$home" PATH="$path" "$@" bash -c '
    source "$1"
    nxrt_host_env_init
    printf "prefix=%s\n" "$NXRT_HOST_HOMEBREW_PREFIX"
    printf "rejected=%s\n" "${NXRT_HOST_HOMEBREW_REJECTED[*]:-}"
    printf "pkg=%s\n" "$NXRT_HOST_PKG_CONFIG"
    printf "pkg_error=%s\n" "$NXRT_HOST_PKG_CONFIG_ERROR"
    printf "pc_path=%s\n" "$NXRT_HOST_PKG_CONFIG_PATH"
    printf "env_pc_path=%s\n" "${PKG_CONFIG_PATH:-}"
    printf "uses=%s\n" "$NXRT_HOST_USES_HOMEBREW"
    printf "lib_dirs=%s\n" "${NXRT_HOST_LIB_DIRS[*]:-}"
    printf "include_dirs=%s\n" "${NXRT_HOST_INCLUDE_DIRS[*]:-}"
    printf "ldflags=%s\n" "${NXRT_HOST_MEDIA_LDFLAGS[*]:-}"
    printf "includes=%s\n" "${NXRT_HOST_MEDIA_INCLUDES[*]:-}"
    printf "PATH=%s\n" "$PATH"
  ' _ "$PREPARE_LIB"
}

expect_value() {
  local output="$1" key="$2" expected="$3" label="$4"
  local line
  line="$(printf '%s\n' "$output" | grep -F "${key}=" | head -n 1)"
  [[ "$line" == "${key}=${expected}" ]] || fail "$label" "expected ${key}=${expected}, got: $line"
}

SYSTEM="$WORK/system"
make_pkg_config "$SYSTEM" "$WORK/system-pc"
write_packages "$WORK/system-pc" /usr/lib /usr/include opus vpx vorbis ogg dav1d

BREW="$WORK/brew"
mkdir -p "$BREW/lib/pkgconfig" "$BREW/lib" "$BREW/include"
write_elf "$BREW/bin/pkg-config" 62
write_packages "$BREW/lib/pkgconfig" "$BREW/lib" "$BREW/include" opus vpx vorbis ogg dav1d

# 1. A working system pkg-config is preserved; the Homebrew directory is only appended to PATH.
OUT="$(snapshot "$WORK/home" "$SYSTEM/bin:/usr/bin:/bin" HOMEBREW_PREFIX="$BREW")"
expect_value "$OUT" "prefix" "$BREW" "valid Homebrew prefix is detected"
expect_value "$OUT" "uses" "0" "working system packages are not replaced by Homebrew"
expect_value "$OUT" "pc_path" "" "system search path stays unchanged"
expect_value "$OUT" "lib_dirs" "" "no Homebrew loader directory is added for system packages"
expect_value "$OUT" "ldflags" "" "no Homebrew link flags are added for system packages"
if [[ "$OUT" != *"PATH=$SYSTEM/bin:/usr/bin:/bin:$BREW/bin"* ]]; then
  fail "Homebrew bin is appended to PATH" "$OUT"
fi
ok "working system discovery preserves system packages"

# 2. Missing system packages fall back to the validated Homebrew prefix and explicit entries stay first.
EMPTY_SYSTEM="$WORK/empty-system"
make_pkg_config "$EMPTY_SYSTEM" "$WORK/no-system-pc"
USER_PC="$WORK/user-pc"
write_packages "$USER_PC" /user/lib /user/include opus
OUT="$(snapshot "$WORK/home" "$EMPTY_SYSTEM/bin:/usr/bin:/bin" \
  HOMEBREW_PREFIX="$BREW" PKG_CONFIG_PATH="$USER_PC")"
expect_value "$OUT" "uses" "1" "missing system packages resolve through Homebrew"
expect_value "$OUT" "pc_path" "$USER_PC:$BREW/lib/pkgconfig" "explicit PKG_CONFIG_PATH stays first"
expect_value "$OUT" "lib_dirs" "$BREW/lib" "Homebrew libdir is named"
expect_value "$OUT" "include_dirs" "$BREW/include" "Homebrew includedir is named"
expect_value "$OUT" "ldflags" "-L$BREW/lib -Wl,-rpath,$BREW/lib" "linker flags carry the Homebrew libdir"
expect_value "$OUT" "includes" "-idirafter $BREW/include" "compiler gets an after-system include path"
ok "missing system packages use the validated Homebrew fallback"

# 3. A wrong-architecture Homebrew prefix is rejected with the exact reason and not used.
WRONG="$WORK/wrong-arch"
mkdir -p "$WRONG/lib/pkgconfig" "$WRONG/lib" "$WRONG/include"
write_elf "$WRONG/bin/pkg-config" 183
write_packages "$WRONG/lib/pkgconfig" "$WRONG/lib" "$WRONG/include" opus vpx vorbis ogg dav1d
OUT="$(snapshot "$WORK/home" "$EMPTY_SYSTEM/bin:/usr/bin:/bin" HOMEBREW_PREFIX="$WRONG")"
expect_value "$OUT" "prefix" "" "wrong-architecture prefix is not selected"
MLINE="$(printf '%s\n' "$OUT" | grep -F 'rejected=' | head -n 1)"
[[ "$MLINE" == *"ELF machine 183"* && "$MLINE" == *"expected 62"* ]] ||
  fail "wrong-architecture rejection names the architecture" "$MLINE"
expect_value "$OUT" "pc_path" "" "wrong-architecture prefix adds no pkg-config path"
ok "wrong-architecture Homebrew prefix is rejected with a named reason"

# 4. runtime_prereqs names missing packages, the effective pkg-config and the search path.
TOOLS="$WORK/tools-bin"
mkdir -p "$TOOLS"
for tool in cmake ninja cc ar python3 flock find xargs clang++; do
  printf '#!/bin/sh\nexit 0\n' >"$TOOLS/$tool"
  chmod +x "$TOOLS/$tool"
done
cp "$EMPTY_SYSTEM/bin/pkg-config" "$TOOLS/pkg-config"
set +e
PREREQ_OUT="$(env -i HOME="$WORK/home" PATH="$TOOLS:/usr/bin:/bin" HOMEBREW_PREFIX="$WRONG" \
  bash -c 'source "$1"; runtime_prereqs' _ "$PREPARE_LIB" 2>&1)"
PREREQ_RC=$?
set -e
[[ "$PREREQ_RC" == 2 ]] || fail "runtime_prereqs refuses missing packages" "$PREREQ_OUT"
[[ "$PREREQ_OUT" == *"opus"* && "$PREREQ_OUT" == *"dav1d"* ]] ||
  fail "runtime_prereqs names the missing packages" "$PREREQ_OUT"
[[ "$PREREQ_OUT" == *"pkg-config: $TOOLS/pkg-config"* ]] ||
  fail "runtime_prereqs names the effective pkg-config" "$PREREQ_OUT"
[[ "$PREREQ_OUT" == *"search path: pkg-config default paths"* ]] ||
  fail "runtime_prereqs names the search path" "$PREREQ_OUT"
[[ "$PREREQ_OUT" == *"unusable Homebrew prefix: $WRONG"* ]] ||
  fail "runtime_prereqs names the rejected prefix" "$PREREQ_OUT"
ok "missing package diagnostics name the inputs, executable and search path"

# 5. Repeated and trailing-empty PKG_CONFIG_PATH entries are normalized without reordering.
DUP_PC="$WORK/dup-pc"
write_packages "$DUP_PC" /usr/lib /usr/include opus vpx vorbis ogg dav1d
OUT="$(snapshot "$WORK/home" "$SYSTEM/bin:/usr/bin:/bin" \
  PKG_CONFIG_PATH="$DUP_PC:$DUP_PC:$WORK/system-pc:")"
expect_value "$OUT" "env_pc_path" "$DUP_PC:$WORK/system-pc" "launcher search path drops duplicates and empty entries"
expect_value "$OUT" "pc_path" "$DUP_PC:$WORK/system-pc" "reported search path is normalized"
ok "repeated pkg-config search paths are normalized"

# 6. The CMake configure receives the effective pkg-config and Homebrew include path.
CMAKE_ARGS="$WORK/cmake.args"
cat >"$TOOLS/cmake" <<EOF
#!/bin/sh
printf '%s\n' "\$@" >"$CMAKE_ARGS"
EOF
chmod +x "$TOOLS/cmake"
OUT="$(env -i HOME="$WORK/home" PATH="$TOOLS:/usr/bin:/bin" HOMEBREW_PREFIX="$BREW" \
  bash -c 'source "$1"; RT=/tmp/runtime-native; nxrt_host_env_init; runtime_configure /tmp/build' _ "$PREPARE_LIB")"
grep -Fq -- "-DPKG_CONFIG_EXECUTABLE=$TOOLS/pkg-config" "$CMAKE_ARGS" ||
  fail "CMake configure names the effective pkg-config" "$(cat "$CMAKE_ARGS")"
grep -Fq -- "-idirafter $BREW/include" "$CMAKE_ARGS" ||
  fail "CMake configure carries the Homebrew include path" "$(cat "$CMAKE_ARGS")"
ok "CMake configure uses the same discovery result"

echo "host environment discovery test: $TESTS checks passed"
