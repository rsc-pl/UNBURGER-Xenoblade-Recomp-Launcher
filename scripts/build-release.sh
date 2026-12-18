#!/usr/bin/env bash
# Build and verify the complete launcher release for Linux x86_64 and Windows x64 from the public
# source tree. The Linux build runs build-appimage.sh in the staging directory. The Windows package
# is a cross build from Linux using cargo-xwin and an MSVC-compatible toolchain.
set -euo pipefail
umask 022

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." >/dev/null 2>&1 && pwd -P)"

log() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Usage: ./scripts/build-release.sh [OPTIONS]

Build and verify the launcher release from the public source tree. With no options the Linux
AppImage, its tar.zst distribution archive and the Windows x64 ZIP package are built into the
output directory. The staging directory is <DIST>/.work; only final files are published to DIST.

Options:
  --linux-only       build only the Linux AppImage and tar.zst
  --windows-only     build only the Windows ZIP package
  --latest           Linux profile: use the host toolchain without a GLIBC ceiling
  --glibc VERSION    Linux profile: target and enforce GLIBC VERSION (default 2.35)
  --jobs N           parallel Cargo and CMake/Ninja jobs (default: CARGO_BUILD_JOBS, then
                     CMAKE_BUILD_PARALLEL_LEVEL, then the online CPU count capped at 8)
  --keep-work        keep <DIST>/.work after a successful build; the staging directory is removed
                     after a successful build by default and left in place on failure
  -h, --help         show this help

Environment:
  DIST               output directory (default: <repository>/dist)
  VERSION            release version; must match LAUNCHER_PRODUCT_VERSION in
                     launcher/crates/launcher-core/src/version.rs
  CARGO_BUILD_JOBS   default job count when --jobs is not given
  CMAKE_BUILD_PARALLEL_LEVEL
                     default job count when --jobs and CARGO_BUILD_JOBS are not given
  XWIN_CACHE_DIR     cargo-xwin cache containing xwin/crt and xwin/sdk (default:
                     ${XDG_CACHE_HOME:-$HOME/.cache}/cargo-xwin)
  XC2_PYTHON_PAYLOAD_CACHE_WINDOWS
                     cache for pinned Windows Python payload inputs (default:
                     ${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/windows-python-payload-inputs)
  XC2_ZIG_ARCHIVE    pre-repacked Zig toolchain archive; its size and SHA-256 are verified and it
                     is used directly
  XC2_ZIG_SOURCE_ARCHIVE
                     official Zig Windows source archive to repack when XC2_ZIG_ARCHIVE is unset
  NXRT_DEPS_DIR      cache for pinned Windows runtime graphics dependencies (default under the
                     staging directory)
  NXRT_LIBVPX_ROOT, NXRT_VORBIS_ROOT, NXRT_OPUS_ROOT
                     optional static x64 codec roots for the Windows runtime
  XDG_CACHE_HOME     cache root for the default Windows SDK, Python payload and Zig source caches

Outputs in DIST (default <repository>/dist):
  Xenoblade-Recomp-Launcher-<version>-x86_64.AppImage and .sha256
  Xenoblade-Recomp-Launcher-<version>-x86_64.tar.zst and .sha256
  Xenoblade-Recomp-Launcher-<version>-windows-x64.zip
  SHA256SUMS, BUILD-INFO.txt

SHA256SUMS and BUILD-INFO.txt describe the artifacts produced by the selected platform build.
When only one platform is selected, files from the other platform already in DIST are left
untouched.
EOF
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1 ${2:+($2)}"
}

verify_pinned_file() {
    local path="$1" expected_size="$2" expected_sha="$3" label="$4"
    [[ -f "$path" ]] || die "$label does not exist: $path"
    local actual_size actual_sha
    actual_size="$(stat -c %s -- "$path")"
    actual_sha="$(sha256sum -- "$path" | cut -d' ' -f1)"
    [[ "$actual_size" == "$expected_size" && "$actual_sha" == "$expected_sha" ]] ||
        die "$label does not match the pinned identity (size=$actual_size, sha256=$actual_sha)"
}

verify_sidecar() {
    local artifact="$1" sidecar="$1.sha256"
    [[ -f "$sidecar" ]] || die "checksum sidecar is missing: $sidecar"
    local expected line
    expected="$(sha256sum -- "$artifact" | cut -d' ' -f1)"
    line="$(tr -d '\r\n' < "$sidecar")"
    [[ "$line" == "$expected  $(basename -- "$artifact")" ]] ||
        die "checksum sidecar does not match $artifact: $sidecar"
    (cd "$(dirname -- "$artifact")" && sha256sum -c "$(basename -- "$sidecar")" >/dev/null) ||
        die "checksum verification failed: $sidecar"
}

cleanup_publish_temps() {
    local temp
    if (( ${#PUBLISH_TEMPS[@]} > 0 )); then
        for temp in "${PUBLISH_TEMPS[@]}"; do
            [[ -n "$temp" ]] && rm -f -- "$temp"
        done
    fi
}

PUBLISH_TEMPS=()
trap cleanup_publish_temps EXIT

build_linux=true
build_windows=true
platform_choice=""
profile_selected=false
linux_args=()
release_glibc=""
jobs_arg=""
keep_work=false

while (( $# )); do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --linux-only|--windows-only)
            if [[ -n "$platform_choice" && "$platform_choice" != "$1" ]]; then
                die "choose only one of --linux-only and --windows-only"
            fi
            platform_choice="$1"
            if [[ "$1" == "--linux-only" ]]; then
                build_linux=true
                build_windows=false
            else
                build_linux=false
                build_windows=true
            fi
            ;;
        --latest|--glibc|--glibc=*)
            [[ "$profile_selected" == false ]] || die "choose only one GLIBC profile"
            profile_selected=true
            case "$1" in
                --latest)
                    release_glibc=""
                    linux_args=(--latest)
                    ;;
                --glibc)
                    (( $# >= 2 )) || die "--glibc requires a version (e.g. 2.35)"
                    shift
                    release_glibc="$1"
                    [[ -n "$release_glibc" ]] || die "--glibc requires a version"
                    linux_args=(--glibc "$release_glibc")
                    ;;
                --glibc=*)
                    release_glibc="${1#--glibc=}"
                    [[ -n "$release_glibc" ]] || die "--glibc requires a version"
                    linux_args=(--glibc "$release_glibc")
                    ;;
            esac
            if [[ -n "$release_glibc" ]]; then
                [[ "$release_glibc" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] ||
                    die "invalid GLIBC version: $release_glibc (expected e.g. 2.35)"
            fi
            ;;
        --jobs)
            (( $# >= 2 )) || die "--jobs requires a positive integer"
            shift
            jobs_arg="$1"
            ;;
        --jobs=*)
            jobs_arg="${1#--jobs=}"
            ;;
        --keep-work)
            keep_work=true
            ;;
        *)
            die "unknown argument: $1 (try --help)"
            ;;
    esac
    shift
done

if [[ "$build_linux" == false ]] && [[ "$profile_selected" == true ]]; then
    die "--latest and --glibc apply only to the Linux build"
fi

host_os="$(uname -s)"
[[ "$host_os" == "Linux" ]] || die "the release build runs on Linux x86_64 hosts; found $host_os"
host_arch="$(uname -m)"
[[ "$host_arch" == "x86_64" ]] || die "the release build runs on Linux x86_64 hosts; found $host_arch"
[[ -n "${HOME:-}" ]] || die "HOME is not set; set HOME to a writable home directory"

VERSION_FILE="$ROOT/launcher/crates/launcher-core/src/version.rs"
[[ -f "$VERSION_FILE" ]] || die "product version file not found: $VERSION_FILE"
PRODUCT_VERSION="$(sed -n 's/^pub const LAUNCHER_PRODUCT_VERSION: &str = "\([0-9][0-9.]*\)";$/\1/p' "$VERSION_FILE")"
[[ -n "$PRODUCT_VERSION" ]] || die "could not read LAUNCHER_PRODUCT_VERSION from $VERSION_FILE"
if [[ -n "${VERSION:-}" ]]; then
    [[ "$VERSION" == "$PRODUCT_VERSION" ]] ||
        die "VERSION=$VERSION does not match the product version $PRODUCT_VERSION in $VERSION_FILE"
fi
unset VERSION
[[ "$PRODUCT_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "product version is not four numeric components: $PRODUCT_VERSION"

if [[ -n "$jobs_arg" ]]; then
    JOBS="$jobs_arg"
elif [[ -n "${CARGO_BUILD_JOBS:-}" ]]; then
    JOBS="$CARGO_BUILD_JOBS"
elif [[ -n "${CMAKE_BUILD_PARALLEL_LEVEL:-}" ]]; then
    JOBS="$CMAKE_BUILD_PARALLEL_LEVEL"
else
    JOBS="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"
    [[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || JOBS=4
    (( JOBS > 8 )) && JOBS=8
fi
[[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "invalid job count: $JOBS (expected a positive integer)"
export CARGO_BUILD_JOBS="$JOBS" CMAKE_BUILD_PARALLEL_LEVEL="$JOBS"

need python3 "install Python 3"
need sha256sum "install coreutils"
need readlink "install coreutils"

DIST_INPUT="${DIST:-$ROOT/dist}"
DIST_RESOLVED="$(readlink -m -- "$DIST_INPUT")" || die "cannot resolve output directory: $DIST_INPUT"
case "$DIST_RESOLVED/" in
    "$ROOT/"|"$ROOT/packaging/"*|"$ROOT/launcher/"*|"$ROOT/docs/"*|\
    "$ROOT/runtime-native/"*|"$ROOT/shader-harness/"*|"$ROOT/scripts/"*)
        die "DIST must not resolve into the source tree: $DIST_INPUT" ;;
esac
mkdir -p -- "$DIST_RESOLVED" || die "cannot create output directory: $DIST_INPUT"
DIST="$(cd -- "$DIST_RESOLVED" >/dev/null 2>&1 && pwd -P)" || die "cannot resolve output directory: $DIST_INPUT"
WORK="$DIST/.work"

ZIG_SOURCE_SIZE=100268137
ZIG_SOURCE_SHA256="b5663f69581dcf391293fbf16c06cb80d81d806545ce618b4d0bab7f0eb8c428"
ZIG_SIZE=105134692
ZIG_SHA256="a6c476d36fc478e7ff81ef8f100c0b1135731f32a091b58aee9e7e8df42ad334"

check_windows_prerequisites() {
    need cargo "install the Rust toolchain (https://rustup.rs) and run cargo --version"
    if ! cargo xwin --help >/dev/null 2>&1; then
        die "the cargo xwin subcommand is not available; install cargo-xwin with 'cargo install cargo-xwin' and ensure 'cargo xwin --help' succeeds"
    fi
    need clang-cl "install Clang/LLVM with clang-cl, lld-link, llvm-lib and llvm-rc"
    need lld-link "install Clang/LLVM with clang-cl, lld-link, llvm-lib and llvm-rc"
    need llvm-lib "install Clang/LLVM with clang-cl, lld-link, llvm-lib and llvm-rc"
    need llvm-rc "install Clang/LLVM with clang-cl, lld-link, llvm-lib and llvm-rc"
    need cmake "install CMake 3.25 or newer"
    need ninja "install Ninja"
    need python3 "install Python 3"
    need curl "install curl"
    need tar "install tar"
    need sha256sum "install coreutils"
    need find "install findutils"
    need install "install coreutils"
    need strings "install binutils"
    need readelf "install binutils"
    need zstd "install zstd"

    local required
    for required in \
        "$ROOT/launcher/Cargo.toml" \
        "$ROOT/packaging/build_windows_package.py" \
        "$ROOT/packaging/build_python_payload_windows.py" \
        "$ROOT/packaging/verify_python_payload_windows.py" \
        "$ROOT/packaging/repack_zig_windows.py" \
        "$ROOT/packaging/python-payload-pins-windows.json" \
        "$ROOT/shader-harness/build-win.sh" \
        "$ROOT/runtime-native/CMakeLists.txt"; do
        [[ -f "$required" ]] || die "required public input is missing: $required"
    done

    local xwin_input="${XWIN_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/cargo-xwin}"
    [[ -d "$xwin_input" ]] ||
        die "Windows SDK cache directory not found: $xwin_input; set XWIN_CACHE_DIR or populate it with the cargo-xwin cache"
    XWIN_CACHE_DIR="$(cd -- "$xwin_input" >/dev/null 2>&1 && pwd -P)"
    XWIN_ROOT="$XWIN_CACHE_DIR/xwin"
    local rel
    for rel in \
        crt/include sdk/include/ucrt sdk/include/um sdk/include/shared sdk/include/winrt \
        crt/lib/x86_64 sdk/lib/um/x86_64 sdk/lib/ucrt/x86_64; do
        [[ -d "$XWIN_ROOT/$rel" ]] ||
            die "Windows SDK cache is incomplete at $XWIN_ROOT: missing $rel; prepare the cargo-xwin cache or set XWIN_CACHE_DIR"
    done
    export XWIN_CACHE_DIR

    if [[ -n "${XC2_ZIG_ARCHIVE:-}" ]]; then
        verify_pinned_file "$XC2_ZIG_ARCHIVE" "$ZIG_SIZE" "$ZIG_SHA256" "XC2_ZIG_ARCHIVE"
    elif [[ -n "${XC2_ZIG_SOURCE_ARCHIVE:-}" ]]; then
        verify_pinned_file "$XC2_ZIG_SOURCE_ARCHIVE" "$ZIG_SOURCE_SIZE" "$ZIG_SOURCE_SHA256" \
            "XC2_ZIG_SOURCE_ARCHIVE"
    fi
}

build_linux_release() {
    local out="$WORK/linux"
    log "building the Linux AppImage and tar.zst in $out"
    if ! (cd "$ROOT" && OUT="$out" APPDIR="$out/AppDir" \
            "${BASH:-bash}" "$ROOT/build-appimage.sh" "${linux_args[@]}"); then
        die "the Linux release build failed"
    fi
    LINUX_IMAGE="$out/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-x86_64.AppImage"
    LINUX_TAR="$out/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-x86_64.tar.zst"
    [[ -f "$LINUX_IMAGE" ]] || die "the Linux AppImage is missing: $LINUX_IMAGE"
    [[ -f "$LINUX_TAR" ]] || die "the Linux tar.zst archive is missing: $LINUX_TAR"
    verify_sidecar "$LINUX_IMAGE"
    verify_sidecar "$LINUX_TAR"
    LINUX_MANIFEST="$out/AppDir/usr/share/xenoblade-launcher/manifest.json"
    [[ -f "$LINUX_MANIFEST" ]] || die "the Linux package manifest is missing: $LINUX_MANIFEST"
    log "Linux artifacts ready: $(basename -- "$LINUX_IMAGE"), $(basename -- "$LINUX_TAR")"
}

build_windows_release() {
    local winwork="$WORK/windows"
    local xwin_root="$XWIN_ROOT"
    mkdir -p -- "$winwork"

    log "building the Windows launcher with cargo xwin"
    local cl_flags="--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link"
    local rel
    for rel in crt/include sdk/include/ucrt sdk/include/um sdk/include/shared sdk/include/winrt; do
        cl_flags+=" /imsvc $xwin_root/$rel"
    done
    local cargo_home_dir="${CARGO_HOME:-$HOME/.cargo}"
    cargo_home_dir="$(readlink -m -- "$cargo_home_dir")"
    local norm_rustflags="-C target-feature=+crt-static -C debuginfo=0 -C strip=symbols -C link-arg=/DEBUG:NONE --remap-path-prefix=$ROOT=/build/xc2 --remap-path-prefix=$cargo_home_dir=/build/cargo --remap-path-prefix=$XWIN_CACHE_DIR=/build/xwin -C link-arg=-nodefaultlib:ucrt -C link-arg=-defaultlib:libucrt"
    local aws_cflags="$cl_flags -fmacro-prefix-map=$ROOT=/build/xc2 -fmacro-prefix-map=$cargo_home_dir=/build/cargo -fmacro-prefix-map=$XWIN_CACHE_DIR=/build/xwin"
    local target_rustflags="-C linker-flavor=lld-link -Lnative=$xwin_root/crt/lib/x86_64 -Lnative=$xwin_root/sdk/lib/um/x86_64 -Lnative=$xwin_root/sdk/lib/ucrt/x86_64"
    local bindgen_args="-I$xwin_root/crt/include -I$xwin_root/sdk/include/ucrt -I$xwin_root/sdk/include/um -I$xwin_root/sdk/include/shared -I$xwin_root/sdk/include/winrt"
    local exe_src="$ROOT/launcher/target/x86_64-pc-windows-msvc/release/xenoblade-launcher.exe"
    if ! (
        cd "$ROOT"
        export XWIN_CACHE_DIR
        export RUSTFLAGS="$norm_rustflags${RUSTFLAGS:+ $RUSTFLAGS}"
        export CFLAGS_x86_64_pc_windows_msvc="$cl_flags"
        export CXXFLAGS_x86_64_pc_windows_msvc="$cl_flags /EHsc"
        export CL_FLAGS="$cl_flags"
        export RCFLAGS="$bindgen_args"
        export AWS_LC_SYS_TARGET_CFLAGS_x86_64_pc_windows_msvc="$aws_cflags"
        export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link
        export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="$target_rustflags"
        export AR_x86_64_pc_windows_msvc=llvm-lib
        export CC_x86_64_pc_windows_msvc=clang-cl
        export CXX_x86_64_pc_windows_msvc=clang-cl
        export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_msvc="$bindgen_args"
        cargo xwin build --manifest-path "$ROOT/launcher/Cargo.toml" --release --locked \
            -p xenoblade-launcher --target x86_64-pc-windows-msvc
    ); then
        die "the Windows launcher build failed"
    fi
    [[ -f "$exe_src" ]] || die "the Windows launcher build did not produce $exe_src"
    if ! python3 - "$exe_src" <<'PY'
import pathlib
import struct
import sys

path = pathlib.Path(sys.argv[1])
with path.open("rb") as handle:
    data = handle.read(4096)
if len(data) < 0x40 or data[:2] != b"MZ":
    raise SystemExit(f"{path} is not an MZ executable")
pe = struct.unpack_from("<I", data, 0x3c)[0]
if pe + 24 > len(data) or data[pe:pe + 4] != b"PE\0\0":
    raise SystemExit(f"{path} has no PE header")
machine = struct.unpack_from("<H", data, pe + 4)[0]
if machine != 0x8664:
    raise SystemExit(f"{path} is not an x86-64 PE image (machine 0x{machine:04x})")
characteristics = struct.unpack_from("<H", data, pe + 22)[0]
if characteristics & 0x2000:
    raise SystemExit(f"{path} is a DLL, not an executable")
if struct.unpack_from("<H", data, pe + 24)[0] != 0x20b:
    raise SystemExit(f"{path} is not a PE32+ image")
PY
    then
        die "the Windows launcher is not a PE32+ x86-64 executable"
    fi
    LAUNCHER_EXE="$winwork/launcher/xenoblade-launcher.exe"
    mkdir -p -- "$(dirname -- "$LAUNCHER_EXE")"
    install -m 0755 "$exe_src" "$LAUNCHER_EXE"

    log "configuring and building the Windows runtime DLLs"
    WINDOWS_RUNTIME_BUILD="$winwork/runtime-build"
    local runtime_deps="${NXRT_DEPS_DIR:-$winwork/runtime-deps}"
    mkdir -p -- "$runtime_deps"
    runtime_deps="$(cd -- "$runtime_deps" >/dev/null 2>&1 && pwd -P)"
    local runtime_include="$xwin_root/crt/include;$xwin_root/sdk/include/ucrt;$xwin_root/sdk/include/shared;$xwin_root/sdk/include/um;$xwin_root/sdk/include/winrt"
    if [[ -d "$xwin_root/sdk/include/cppwinrt" ]]; then
        runtime_include+=";$xwin_root/sdk/include/cppwinrt"
    fi
    local runtime_lib="$xwin_root/crt/lib/x86_64;$xwin_root/sdk/lib/um/x86_64;$xwin_root/sdk/lib/ucrt/x86_64"
    local cmake_args=(
        -S "$ROOT/runtime-native" -B "$WINDOWS_RUNTIME_BUILD" -G Ninja
        -DCMAKE_SYSTEM_NAME=Windows
        -DCMAKE_C_COMPILER=clang-cl
        -DCMAKE_CXX_COMPILER=clang-cl
        -DCMAKE_LINKER=lld-link
        -DCMAKE_AR=llvm-lib
        -DCMAKE_RC_COMPILER=llvm-rc
        -DCMAKE_BUILD_TYPE=Release
        -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded
        "-DCMAKE_SHARED_LINKER_FLAGS=/machine:x64 /libpath:$xwin_root/crt/lib/x86_64 /libpath:$xwin_root/sdk/lib/um/x86_64 /libpath:$xwin_root/sdk/lib/ucrt/x86_64"
        -DNXRT_BUILD_TESTS=OFF
        -DNXRT_BUILD_GFX=ON
        -DNXRT_ASTC2BC7=ON
        -DNXRT_BUILD_GAMES=ON
        "-DNXRT_GAMES=xc2ns2;xc3ns2;xc1de;xcxns2"
        -DNXRT_DAV1D=ON
        -DNXRT_DAV1D_ASM=OFF
        "-DNXRT_RUNTIME_BUILD_STAMP=$PRODUCT_VERSION"
        "-DNXRT_BUILD_COMMIT=$PRODUCT_VERSION"
        "-DNXRT_DEPS_DIR=$runtime_deps"
    )
    local rootvar
    for rootvar in NXRT_LIBVPX_ROOT NXRT_VORBIS_ROOT NXRT_OPUS_ROOT; do
        if [[ -n "${!rootvar:-}" ]]; then
            cmake_args+=("-D$rootvar=${!rootvar}")
        fi
    done
    if ! (
        export INCLUDE="$runtime_include" LIB="$runtime_lib"
        cmake "${cmake_args[@]}"
    ); then
        die "the Windows runtime configure failed; graphics dependencies are fetched into NXRT_DEPS_DIR when missing: $runtime_deps"
    fi
    if ! (
        export INCLUDE="$runtime_include" LIB="$runtime_lib"
        cmake --build "$WINDOWS_RUNTIME_BUILD" --target xc2_rt xc3_rt xc1_rt xcx_rt -j "$JOBS"
    ); then
        die "the Windows runtime build failed"
    fi
    local title ext
    for title in xc2 xc3 xc1 xcx; do
        for ext in dll lib map; do
            [[ -f "$WINDOWS_RUNTIME_BUILD/${title}_rt.$ext" ]] ||
                die "the Windows runtime build did not produce ${title}_rt.$ext"
        done
    done

    log "building the Windows shader harness"
    local harness_dir="$winwork/shader-harness"
    if ! "${BASH:-bash}" "$ROOT/shader-harness/build-win.sh" "$harness_dir"; then
        die "the Windows shader harness build failed"
    fi
    [[ -f "$harness_dir/manifest.json" ]] ||
        die "the Windows shader harness output has no manifest.json: $harness_dir"
    [[ -f "$harness_dir/spirv_harness.exe" ]] ||
        die "the Windows shader harness output has no spirv_harness.exe: $harness_dir"

    log "building the Windows Python payload"
    local payload_cache="${XC2_PYTHON_PAYLOAD_CACHE_WINDOWS:-${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/windows-python-payload-inputs}"
    mkdir -p -- "$payload_cache"
    local payload_dir="$winwork/python-payload"
    local payload_zip="$winwork/python-payload-win-x64-3.13.18.zip"
    if ! python3 "$ROOT/packaging/build_python_payload_windows.py" \
        --pins "$ROOT/packaging/python-payload-pins-windows.json" \
        --downloads-cache "$payload_cache" \
        --output "$payload_dir" \
        --archive "$payload_zip" \
        --download; then
        die "the Windows Python payload build failed"
    fi
    [[ -f "$payload_zip" ]] || die "the Windows Python payload archive is missing: $payload_zip"
    if ! python3 "$ROOT/packaging/verify_python_payload_windows.py" --payload "$payload_zip"; then
        die "the Windows Python payload verification failed"
    fi

    log "preparing the Windows Zig toolchain"
    local zig_archive="$winwork/zig-x86_64-windows-0.17.0.zip"
    if [[ -n "${XC2_ZIG_ARCHIVE:-}" ]]; then
        local provided_zig
        provided_zig="$(readlink -f -- "$XC2_ZIG_ARCHIVE")"
        verify_pinned_file "$provided_zig" "$ZIG_SIZE" "$ZIG_SHA256" "XC2_ZIG_ARCHIVE"
        zig_archive="$provided_zig"
    else
        if [[ -n "${XC2_ZIG_SOURCE_ARCHIVE:-}" ]]; then
            local source_zig
            source_zig="$(readlink -f -- "$XC2_ZIG_SOURCE_ARCHIVE")"
            verify_pinned_file "$source_zig" "$ZIG_SOURCE_SIZE" "$ZIG_SOURCE_SHA256" \
                "XC2_ZIG_SOURCE_ARCHIVE"
            if ! python3 "$ROOT/packaging/repack_zig_windows.py" \
                --source "$source_zig" --output "$zig_archive"; then
                die "the Zig Windows toolchain repack failed"
            fi
        else
            local zig_cache="${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/zig-windows-0.17.0"
            mkdir -p -- "$zig_cache"
            if ! python3 "$ROOT/packaging/repack_zig_windows.py" \
                --cache-dir "$zig_cache" --output "$zig_archive"; then
                die "the Zig Windows toolchain could not be obtained or repacked; set XC2_ZIG_SOURCE_ARCHIVE to the official archive or XC2_ZIG_ARCHIVE to a repacked archive"
            fi
        fi
        [[ -f "$zig_archive" ]] || die "the repacked Zig archive is missing: $zig_archive"
        verify_pinned_file "$zig_archive" "$ZIG_SIZE" "$ZIG_SHA256" "the repacked Zig archive"
    fi
    ZIG_ARCHIVE_PATH="$zig_archive"

    log "assembling and verifying the Windows package"
    local package_name="Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64"
    local package_dir="$winwork/package/$package_name"
    local package_zip="$winwork/$package_name.zip"
    if ! python3 "$ROOT/packaging/build_windows_package.py" --mode assemble \
        --version "$PRODUCT_VERSION" \
        --launcher "$LAUNCHER_EXE" \
        --runtime-sources "$ROOT/runtime-native" \
        --windows-runtime "$WINDOWS_RUNTIME_BUILD" \
        --harness-dir "$harness_dir" \
        --python-payload "$payload_zip" \
        --zig "$ZIG_ARCHIVE_PATH" \
        --licenses-source "$ROOT" \
        --output "$package_dir" \
        --archive "$package_zip"; then
        die "the Windows package assembly failed"
    fi
    [[ -f "$package_zip" ]] || die "the Windows package ZIP is missing: $package_zip"
    if ! python3 "$ROOT/packaging/build_windows_package.py" --mode verify --package "$package_zip"; then
        die "the Windows package verification failed"
    fi
    WINDOWS_PACKAGE_ZIP="$package_zip"
    WINDOWS_PACKAGE_MANIFEST="$package_dir/manifest.json"
    [[ -f "$WINDOWS_PACKAGE_MANIFEST" ]] ||
        die "the Windows package manifest is missing: $WINDOWS_PACKAGE_MANIFEST"
    log "Windows package ready: $(basename -- "$WINDOWS_PACKAGE_ZIP")"
}

stage_copy() {
    local src="$1" dst="$2"
    [[ -f "$src" ]] || die "required build artifact is missing: $src"
    cp -- "$src" "$dst" || die "could not copy $src to $dst"
    chmod --reference="$src" -- "$dst" || die "could not set mode on $dst"
}

write_release_metadata() {
    local final_dir="$1" build_utc="$2"
    python3 - "$final_dir" "$PRODUCT_VERSION" "$build_utc" "$build_linux" "$build_windows" \
        "${LINUX_MANIFEST:-}" "${WINDOWS_PACKAGE_MANIFEST:-}" <<'PY'
import hashlib
import json
import pathlib
import sys

final_dir = pathlib.Path(sys.argv[1])
version = sys.argv[2]
build_utc = sys.argv[3]
build_linux = sys.argv[4] == "true"
build_windows = sys.argv[5] == "true"
linux_manifest_path = sys.argv[6]
windows_manifest_path = sys.argv[7]


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def sha256_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def field(mapping, key, context):
    if not isinstance(mapping, dict) or key not in mapping:
        fail(f"{context} is missing {key}")
    value = mapping[key]
    if not isinstance(value, (str, int)):
        fail(f"{context} field {key} is malformed")
    return value


def mapping_field(mapping, key, context):
    if not isinstance(mapping, dict) or key not in mapping:
        fail(f"{context} is missing {key}")
    value = mapping[key]
    if not isinstance(value, dict):
        fail(f"{context} field {key} is malformed")
    return value


def load_manifest(path_text, context):
    if not path_text:
        fail(f"the {context} manifest path is empty")
    path = pathlib.Path(path_text)
    if not path.is_file():
        fail(f"the {context} manifest is missing: {path}")
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        fail(f"the {context} manifest cannot be read: {exc}")
    if not isinstance(data, dict):
        fail(f"the {context} manifest is malformed")
    return path, data


artifact_names = []
if build_windows:
    artifact_names.append(f"Xenoblade-Recomp-Launcher-{version}-windows-x64.zip")
if build_linux:
    artifact_names.append(f"Xenoblade-Recomp-Launcher-{version}-x86_64.AppImage")
    artifact_names.append(f"Xenoblade-Recomp-Launcher-{version}-x86_64.tar.zst")

checksum_lines = []
artifact_blocks = []
for name in artifact_names:
    path = final_dir / name
    if not path.is_file():
        fail(f"release artifact is missing: {name}")
    digest = sha256_file(path)
    size = path.stat().st_size
    checksum_lines.append(f"{digest}  {name}\n")
    artifact_blocks.append((name, size, digest))

(final_dir / "SHA256SUMS").write_text("".join(checksum_lines), encoding="utf-8", newline="\n")

lines = [
    "Xenoblade Recomp Launcher release build",
    f"Product version: {version}",
    f"Build date (UTC): {build_utc}",
    "Platforms: " + ", ".join(
        platform for platform, enabled in
        (("linux-x86_64", build_linux), ("windows-x64", build_windows)) if enabled
    ),
    "",
    "Artifacts:",
]
for name, size, digest in artifact_blocks:
    lines.extend([f"  {name}", f"    size: {size} bytes", f"    sha256: {digest}"])

if build_linux:
    manifest_path, manifest = load_manifest(linux_manifest_path, "Linux package")
    manifest_sha = sha256_file(manifest_path)
    if manifest.get("version") != version:
        fail("the Linux package manifest version does not match the release version")
    launcher = mapping_field(manifest, "launcher", "Linux package manifest")
    runtime_sources = mapping_field(manifest, "runtime_sources", "Linux package manifest")
    harness = mapping_field(manifest, "shader_harness", "Linux package manifest")
    payload = mapping_field(manifest, "python_payload", "Linux package manifest")
    lines.extend([
        "",
        "Linux package identities:",
        f"  manifest sha256: {manifest_sha}",
        f"  launcher: {field(launcher, 'path', 'Linux launcher')}",
        f"    sha256: {field(launcher, 'sha256', 'Linux launcher')}",
        f"  runtime source closure digest: {field(runtime_sources, 'digest', 'Linux runtime_sources')}",
        f"  shader harness: version {field(harness, 'version', 'Linux shader_harness')}, contract {field(harness, 'contract', 'Linux shader_harness')}",
        f"    source_digest: {field(harness, 'source_digest', 'Linux shader_harness')}",
        f"    archive_sha256: {field(harness, 'archive_sha256', 'Linux shader_harness')}",
        f"    manifest_sha256: {field(harness, 'manifest_sha256', 'Linux shader_harness')}",
        f"  python payload: version {field(payload, 'version', 'Linux python_payload')}",
        f"    manifest_sha256: {field(payload, 'manifest_sha256', 'Linux python_payload')}",
        f"    tree_digest: {field(payload, 'tree_digest', 'Linux python_payload')}",
        f"    licenses_digest: {field(payload, 'licenses_digest', 'Linux python_payload')}",
    ])

if build_windows:
    manifest_path, manifest = load_manifest(windows_manifest_path, "Windows package")
    manifest_sha = sha256_file(manifest_path)
    if manifest.get("version") != version:
        fail("the Windows package manifest version does not match the release version")
    launcher = mapping_field(manifest, "launcher", "Windows package manifest")
    runtime_sources = mapping_field(manifest, "runtime_sources", "Windows package manifest")
    harness = mapping_field(manifest, "shader_harness", "Windows package manifest")
    payload = mapping_field(manifest, "python_payload", "Windows package manifest")
    runtime = mapping_field(manifest, "windows_runtime", "Windows package manifest")
    titles = mapping_field(runtime, "titles", "Windows windows_runtime")
    toolchain = mapping_field(manifest, "toolchain", "Windows package manifest")
    zig = mapping_field(toolchain, "zig", "Windows toolchain")
    lines.extend([
        "",
        "Windows package identities:",
        f"  manifest sha256: {manifest_sha}",
        f"  launcher: {field(launcher, 'path', 'Windows launcher')}",
        f"    sha256: {field(launcher, 'sha256', 'Windows launcher')}",
        f"  runtime source closure digest: {field(runtime_sources, 'digest', 'Windows runtime_sources')}",
        f"  windows runtime ABI version: {field(runtime, 'abi_version', 'Windows windows_runtime')}",
    ])
    for title in sorted(titles):
        entry = mapping_field(titles, title, "Windows runtime titles")
        lines.append(
            f"  runtime DLL {title}_rt.dll sha256: {field(entry, 'dll_sha256', f'Windows runtime {title}')}"
        )
    lines.extend([
        f"  shader harness: version {field(harness, 'version', 'Windows shader_harness')}, runtime {field(harness, 'runtime_identifier', 'Windows shader_harness')}",
        f"    source_digest: {field(harness, 'source_digest', 'Windows shader_harness')}",
        f"    archive_sha256: {field(harness, 'archive_sha256', 'Windows shader_harness')}",
        f"    manifest_sha256: {field(harness, 'manifest_sha256', 'Windows shader_harness')}",
        f"  python payload: version {field(payload, 'version', 'Windows python_payload')}, abi {field(payload, 'abi', 'Windows python_payload')}",
        f"    archive_sha256: {field(payload, 'archive_sha256', 'Windows python_payload')}",
        f"    archive_size: {field(payload, 'archive_size', 'Windows python_payload')} bytes",
        f"    manifest_sha256: {field(payload, 'manifest_sha256', 'Windows python_payload')}",
        f"    tree_digest: {field(payload, 'tree_digest', 'Windows python_payload')}",
        f"    licenses_digest: {field(payload, 'licenses_digest', 'Windows python_payload')}",
        f"  zig toolchain: version {field(zig, 'version', 'Windows toolchain zig')}",
        f"    archive_sha256: {field(zig, 'archive_sha256', 'Windows toolchain zig')}",
        f"    archive_size: {field(zig, 'archive_size', 'Windows toolchain zig')} bytes",
    ])

text = "\n".join(lines) + "\n"
try:
    text.encode("ascii")
except UnicodeEncodeError:
    fail("BUILD-INFO.txt contains a non-ASCII character")
(final_dir / "BUILD-INFO.txt").write_text(text, encoding="ascii", newline="\n")
PY
}

publish_release_files() {
    local names=("$@")
    local name src temp
    for name in "${names[@]}"; do
        src="$FINAL/$name"
        temp="$DIST/.$name.tmp.$$"
        [[ -f "$src" ]] || die "staged release file is missing: $src"
        cp -- "$src" "$temp" || die "could not stage $name in $DIST"
        chmod --reference="$src" -- "$temp" || die "could not set mode on $DIST/$name"
        PUBLISH_TEMPS+=("$temp")
    done
    for name in "${names[@]}"; do
        mv -f -- "$DIST/.$name.tmp.$$" "$DIST/$name" || die "could not publish $name in $DIST"
    done
    PUBLISH_TEMPS=()
}

if $build_windows; then
    check_windows_prerequisites
fi
if $build_linux; then
    [[ -f "$ROOT/build-appimage.sh" ]] || die "required public input is missing: $ROOT/build-appimage.sh"
fi

rm -rf -- "$WORK"
mkdir -p -- "$WORK"

LINUX_IMAGE=""
LINUX_TAR=""
LINUX_MANIFEST=""
WINDOWS_PACKAGE_ZIP=""
WINDOWS_PACKAGE_MANIFEST=""
LAUNCHER_EXE=""
WINDOWS_RUNTIME_BUILD=""
ZIG_ARCHIVE_PATH=""
export PYTHONDONTWRITEBYTECODE=1

if $build_linux; then
    build_linux_release
fi
if $build_windows; then
    build_windows_release
fi

FINAL="$WORK/final"
rm -rf -- "$FINAL"
mkdir -p -- "$FINAL"

if $build_windows; then
    stage_copy "$WINDOWS_PACKAGE_ZIP" "$FINAL/$(basename -- "$WINDOWS_PACKAGE_ZIP")"
fi
if $build_linux; then
    for artifact in "$LINUX_IMAGE" "$LINUX_TAR" "$LINUX_IMAGE.sha256" "$LINUX_TAR.sha256"; do
        stage_copy "$artifact" "$FINAL/$(basename -- "$artifact")"
    done
fi

BUILD_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
write_release_metadata "$FINAL" "$BUILD_UTC"

(cd "$FINAL" && sha256sum -c SHA256SUMS) ||
    die "release checksum verification failed in the staging directory"
if $build_linux; then
    for sidecar in "$(basename -- "$LINUX_IMAGE").sha256" "$(basename -- "$LINUX_TAR").sha256"; do
        (cd "$FINAL" && sha256sum -c "$sidecar" >/dev/null) ||
            die "checksum sidecar verification failed in the staging directory: $sidecar"
    done
fi

publish_names=()
if $build_windows; then
    publish_names+=("$(basename -- "$WINDOWS_PACKAGE_ZIP")")
fi
if $build_linux; then
    publish_names+=(
        "$(basename -- "$LINUX_IMAGE")"
        "$(basename -- "$LINUX_IMAGE").sha256"
        "$(basename -- "$LINUX_TAR")"
        "$(basename -- "$LINUX_TAR").sha256"
    )
fi
publish_names+=(SHA256SUMS BUILD-INFO.txt)
publish_release_files "${publish_names[@]}"

(cd "$DIST" && sha256sum -c SHA256SUMS) ||
    die "release checksum verification failed in $DIST"
if $build_linux; then
    for sidecar in "$(basename -- "$LINUX_IMAGE").sha256" "$(basename -- "$LINUX_TAR").sha256"; do
        (cd "$DIST" && sha256sum -c "$sidecar" >/dev/null) ||
            die "checksum sidecar verification failed in $DIST: $sidecar"
    done
fi

if $keep_work; then
    log "kept staging directory: $WORK"
else
    rm -rf -- "$WORK"
    log "removed staging directory: $WORK"
fi

log "release $PRODUCT_VERSION complete in $DIST"
log "checksums: $DIST/SHA256SUMS"
log "build info: $DIST/BUILD-INFO.txt"
