#!/usr/bin/env bash
# Build a release AppImage and its distribution tarball from the public source tree.
#
# Usage: ./build-appimage.sh [--latest | --glibc VERSION]
#   (no flag)        target GLIBC 2.39 and enforce that ceiling
#   --latest         use the host toolchain without a GLIBC ceiling
#   --glibc VERSION  target and enforce a specific GLIBC ABI (requires Zig)
#   -h, --help       show this help
#
# Explicit GLIBC flags override the legacy environment inputs below.
# Inputs (all optional):
#   VERSION                      image version label; must equal the product version in
#                                launcher/crates/launcher-core/src/version.rs
#   OUT                          output directory (default <root>/dist)
#   APPDIR                       AppDir path (default <root>/dist/AppDir)
#   APPIMAGETOOL                 an existing appimagetool executable
#   XC2_SHADER_HARNESS_ARTIFACT  use an existing harness bundle instead of building one
#   XC2_SHADER_HARNESS_MANIFEST  manifest for that bundle (default <artifact>.manifest.json)
#   XC2_RELEASE_GLIBC            override the default link ABI (empty: host linker)
#   XC2_MAX_GLIBC                override the default ceiling (empty: no ceiling)
#   NXRT_GFX_BUILD               optional runtime build directory used by Setup, not this script
#
# The launcher is built with path remapping, so panic locations and debug metadata name stable
# prefixes instead of the build machine's Cargo home and checkout. The script also writes a
# root-owned `.tar.zst` around the image. It never reads a private workspace, a historical work
# tree or a previous installation. The shader harness is built from the public source with any
# .NET 10 SDK and carries a generated manifest; its archive SHA-256 is reported after packaging,
# not compared with a historical hash. A failure leaves the build inputs in place and exits
# non-zero; it never substitutes an unverified harness.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd -P)"
OUT="${OUT:-$ROOT/dist}"
APPDIR="${APPDIR:-$OUT/AppDir}"
HARNESS_VERSION="0.3.6-p18"
HARNESS_NAME="spirv-harness-linux-x64-${HARNESS_VERSION}.tar.xz"
HARNESS_CONTRACT="1"
APPIMAGETOOL_SHA256="e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03"
WORK="$OUT/harness-build"
MANIFEST_NAME="manifest.json"

log() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

usage() {
    sed -n '2,/^set -euo pipefail$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

# A normal release uses the compatibility profile. Legacy environment inputs remain independent
# overrides; an explicit command-line profile takes precedence over both.
release_glibc="${XC2_RELEASE_GLIBC-2.39}"
max_glibc="${XC2_MAX_GLIBC-$release_glibc}"
profile_selected=false
while (( $# )); do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --latest|--glibc|--glibc=*)
            [[ "$profile_selected" == false ]] || die "choose only one GLIBC profile"
            profile_selected=true
            case "$1" in
                --latest) release_glibc="" ;;
                --glibc)
                    (( $# >= 2 )) || die "--glibc requires a version (e.g. 2.39)"
                    shift
                    release_glibc="$1"
                    [[ -n "$release_glibc" ]] || die "--glibc requires a version"
                    ;;
                --glibc=*)
                    release_glibc="${1#--glibc=}"
                    [[ -n "$release_glibc" ]] || die "--glibc requires a version"
                    ;;
            esac
            max_glibc="$release_glibc"
            ;;
        *) die "unknown argument: $1 (try --help)" ;;
    esac
    shift
done
for abi in "$release_glibc" "$max_glibc"; do
    [[ -z "$abi" || "$abi" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] ||
        die "invalid GLIBC version: $abi (expected e.g. 2.39)"
done
XC2_RELEASE_GLIBC="$release_glibc"
XC2_MAX_GLIBC="$max_glibc"
log "launcher GLIBC profile: target=${release_glibc:-host}, ceiling=${max_glibc:-none}"

VERSION_FILE="$ROOT/launcher/crates/launcher-core/src/version.rs"
PRODUCT_VERSION="$(sed -n 's/^pub const LAUNCHER_PRODUCT_VERSION: &str = "\([0-9][0-9.]*\)";$/\1/p' "$VERSION_FILE")"
[[ -n "$PRODUCT_VERSION" ]] ||
    die "could not read LAUNCHER_PRODUCT_VERSION from $VERSION_FILE"
VERSION="${VERSION:-$PRODUCT_VERSION}"
[[ "$VERSION" == "$PRODUCT_VERSION" ]] ||
    die "VERSION=$VERSION does not match the product version $PRODUCT_VERSION in $VERSION_FILE"

need() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1 ${2:-}"
}
# Check every prerequisite before starting the expensive build, with a concrete remedy.
need cargo "install the Rust toolchain (https://rustup.rs) and run cargo --version"
need tar "install tar"
need xz "install xz-utils"
need sha256sum "install coreutils"
need install "install coreutils"
need find "install findutils"
need python3 "install python3"
need curl "install curl (used to fetch appimagetool when it is not installed)"
need readlink "install coreutils"
need strings "install binutils (used to inspect the release binary)"
need readelf "install binutils (used to report the GLIBC requirement)"
need zstd "install zstd (used for the distribution tarball)"

# Packaging assets, docs and source trees are inputs. Refuse an output location that resolves into
# the source tree, so no build step can replace a declared source or asset file.
for candidate in "$OUT" "$APPDIR"; do
    resolved="$(readlink -f -- "$candidate" 2>/dev/null || printf '%s' "$candidate")"
    case "$resolved/" in
        "$ROOT/"|"$ROOT/packaging/"*|"$ROOT/launcher/"*|"$ROOT/docs/"*|\
        "$ROOT/runtime-native/"*|"$ROOT/shader-harness/"*|"$ROOT/scripts/"*)
            die "output path must not resolve into the source tree: $candidate" ;;
    esac
done

# The harness is a .NET 10 self-contained publish. Any 10.0.x SDK is accepted; an exact patch
# release is not part of the contract.
if [[ -z "${XC2_SHADER_HARNESS_ARTIFACT:-}" ]]; then
    dotnet_candidates=()
    if [[ -n "${DOTNET_ROOT:-}" ]]; then
        dotnet_candidates+=("$DOTNET_ROOT/dotnet")
    fi
    dotnet_candidates+=("$(command -v dotnet || true)")
    DOTNET=""
    for candidate in "${dotnet_candidates[@]}"; do
        if [[ -n "$candidate" && -x "$candidate" ]]; then
            DOTNET="$candidate"
            break
        fi
    done
    [[ -n "$DOTNET" ]] || die "the .NET 10 SDK was not found; install any .NET 10 SDK (https://dotnet.microsoft.com/download/dotnet/10.0), put dotnet on PATH, or set DOTNET_ROOT"
    DOTNET_VERSION="$("$DOTNET" --version 2>/dev/null || true)"
    case "$DOTNET_VERSION" in
        10.*) ;;
        *) die ".NET SDK 10 is required to build the shader harness; found '${DOTNET_VERSION:-none}' at $DOTNET" ;;
    esac
    log ".NET SDK $DOTNET_VERSION"
fi

# rustc records the absolute source path of every crate, dependencies included, in panic
# locations and debug metadata. Map the Cargo home and this checkout to stable prefixes so the
# package keeps readable diagnostics without the build machine's layout or account name.
CARGO_HOME_DIR="${CARGO_HOME:-${HOME:-/nonexistent}/.cargo}"
REMAP_RUSTFLAGS="${RUSTFLAGS:-}"
if [[ -d "$CARGO_HOME_DIR" ]]; then
    REMAP_RUSTFLAGS+=" --remap-path-prefix=$CARGO_HOME_DIR=/cargo"
fi
REMAP_RUSTFLAGS+=" --remap-path-prefix=$ROOT=/build/xenoblade-launcher"
export RUSTFLAGS="${REMAP_RUSTFLAGS# }"
export CARGO_INCREMENTAL=0

# By default Zig pins the launcher to the release ABI. The host profile leaves the linker
# selection to the local toolchain.
ZIG_LINKER=""
if [[ -n "${XC2_RELEASE_GLIBC:-}" ]]; then
    need zig "install Zig for the selected GLIBC target, or use --latest for a host build"
    mkdir -p "$OUT"
    ZIG_LINKER="$OUT/zig-linker.sh"
    printf '#!/bin/sh\nexec "%s" cc -target x86_64-linux-gnu.%s "$@"\n' \
        "$(command -v zig)" "$XC2_RELEASE_GLIBC" >"$ZIG_LINKER"
    chmod +x "$ZIG_LINKER"
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$ZIG_LINKER"
fi

log "launcher release build"
if ! (cd "$ROOT/launcher" && cargo build --release --locked); then
    [[ -z "$ZIG_LINKER" ]] || rm -f "$ZIG_LINKER"
    die "the launcher release build failed"
fi
[[ -z "$ZIG_LINKER" ]] || rm -f "$ZIG_LINKER"
LAUNCHER_BIN="$ROOT/launcher/target/release/xenoblade-launcher"
[[ -x "$LAUNCHER_BIN" ]] || die "the release build did not produce $LAUNCHER_BIN"
leaked_path="$(
    strings -a "$LAUNCHER_BIN" |
        grep -F -e "$CARGO_HOME_DIR" -e "$ROOT" -e "${HOME:-/nonexistent}" |
        head -n 1 || true
)"
[[ -z "$leaked_path" ]] ||
    die "the release binary still embeds a build-machine path: $leaked_path"

GLIBC_REQUIRED="$(readelf --version-info "$LAUNCHER_BIN" |
    grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1 || true)"
[[ -n "$GLIBC_REQUIRED" ]] || die "the launcher imports no versioned GLIBC symbols"
log "launcher GLIBC requirement: ${GLIBC_REQUIRED#GLIBC_}"
if [[ -n "${XC2_MAX_GLIBC:-}" ]]; then
    highest="$(printf '%s\n%s\n' "${GLIBC_REQUIRED#GLIBC_}" "$XC2_MAX_GLIBC" | sort -V | tail -n 1)"
    [[ "$highest" == "$XC2_MAX_GLIBC" ]] ||
        die "the launcher imports ${GLIBC_REQUIRED}, newer than XC2_MAX_GLIBC=$XC2_MAX_GLIBC"
fi

mkdir -p "$OUT" "$WORK"

verify_harness_bundle() {
    local bundle="$1" manifest="${2:-}" expected_version="$3"
    python3 - "$bundle" "$manifest" "$expected_version" "$HARNESS_CONTRACT" <<'PY'
import hashlib, json, os, subprocess, sys, tarfile, tempfile

bundle, manifest_path, expected_version, contract = sys.argv[1:5]
tmp = tempfile.mkdtemp(prefix="xc2-harness-verify-")
try:
    with tarfile.open(bundle, "r:xz") as archive:
        for member in archive.getmembers():
            name = member.name
            if name.startswith("/") or ".." in name.split("/"):
                raise SystemExit(f"unsafe archive member: {name}")
            if not (member.isfile() or member.isdir()):
                raise SystemExit(f"unsupported archive member: {name}")
        archive.extractall(tmp, filter="data")
    root = os.path.join(tmp, "dist")
    if not os.path.isdir(root):
        raise SystemExit("harness bundle has no dist/ directory")
    manifest_file = os.path.join(root, "manifest.json")
    if not os.path.isfile(manifest_file):
        raise SystemExit("harness bundle has no manifest.json")
    data = json.load(open(manifest_file, encoding="utf-8"))
    if data.get("version") != expected_version:
        raise SystemExit(f"harness version {data.get('version')!r} is not {expected_version!r}")
    if int(data.get("contract", -1)) != int(contract):
        raise SystemExit(f"harness contract {data.get('contract')!r} is not {contract}")
    executable = data.get("executable")
    executable_sha = data.get("executable_sha256")
    if not executable or not executable_sha:
        raise SystemExit("harness manifest has no executable identity")
    listed = {entry["path"]: entry for entry in data.get("files", [])}
    if executable not in listed:
        raise SystemExit("harness manifest does not list its executable")
    for rel, entry in listed.items():
        path = os.path.join(root, rel)
        if not os.path.isfile(path):
            raise SystemExit(f"harness bundle is missing {rel}")
        if os.path.getsize(path) != entry["size"]:
            raise SystemExit(f"harness bundle size mismatch for {rel}")
        digest = hashlib.sha256(open(path, "rb").read()).hexdigest()
        if digest != entry["sha256"]:
            raise SystemExit(f"harness bundle checksum mismatch for {rel}")
    if listed[executable]["sha256"] != executable_sha:
        raise SystemExit("harness executable identity disagrees with its file entry")
    source_digest = data.get("source_digest")
    if not source_digest:
        raise SystemExit("harness manifest has no source_digest")
    if manifest_path:
        with open(manifest_path, "w", encoding="utf-8") as handle:
            json.dump(data, handle, indent=2, sort_keys=True)
            handle.write("\n")
    print(source_digest)
finally:
    subprocess.run(["rm", "-rf", tmp], check=False)
PY
}

HARNESS_ARCHIVE="${XC2_SHADER_HARNESS_ARTIFACT:-}"
BUNDLED_MANIFEST="$OUT/$MANIFEST_NAME"
if [[ -z "$HARNESS_ARCHIVE" ]]; then
    log "building the shader harness from source"
    "$ROOT/shader-harness/build.sh" "$WORK/dist"
    HARNESS_ARCHIVE="$OUT/$HARNESS_NAME"
    (cd "$WORK" && tar --sort=name --mtime='2026-01-01 00:00:00Z' \
        --owner=0 --group=0 --numeric-owner -cJf "$HARNESS_ARCHIVE" dist)
    cp "$WORK/dist/manifest.json" "$BUNDLED_MANIFEST"
else
    [[ -f "$HARNESS_ARCHIVE" ]] || die "shader-harness archive not found: $HARNESS_ARCHIVE"
    [[ -n "${XC2_SHADER_HARNESS_MANIFEST:-}" ]] && BUNDLED_MANIFEST="$XC2_SHADER_HARNESS_MANIFEST"
fi
[[ -f "$HARNESS_ARCHIVE" ]] || die "shader-harness archive not found: $HARNESS_ARCHIVE"

log "verifying the shader harness manifest and files"
SOURCE_DIGEST="$(verify_harness_bundle "$HARNESS_ARCHIVE" "$BUNDLED_MANIFEST" "$HARNESS_VERSION")" || \
    die "the shader-harness bundle failed manifest verification"
[[ -n "$SOURCE_DIGEST" ]] || die "the shader-harness bundle has no source identity"
HARNESS_ARCHIVE_SHA256="$(sha256sum "$HARNESS_ARCHIVE" | cut -d' ' -f1)"
HARNESS_MANIFEST_SHA256="$(sha256sum "$BUNDLED_MANIFEST" | cut -d' ' -f1)"
printf '%s  %s\n' "$HARNESS_ARCHIVE_SHA256" "$(basename "$HARNESS_ARCHIVE")" >"$OUT/$(basename "$HARNESS_NAME").sha256"
log "shader harness: version $HARNESS_VERSION, source $SOURCE_DIGEST"
log "shader harness archive SHA-256: $HARNESS_ARCHIVE_SHA256"

# Bytecode and native object files are generated output; the package carries only source,
# headers, CMake files, pinned dependencies and the vendored boot sources the build scripts read.
log "assembling AppDir at $APPDIR"
rm -rf "$APPDIR"
install -d "$APPDIR/usr/bin" "$APPDIR/usr/share/applications"
install -d "$APPDIR/usr/share/icons/hicolor/256x256/apps"
install -d "$APPDIR/usr/share/xenoblade-launcher/shader-harness"
install -d "$APPDIR/usr/share/xenoblade-launcher/runtime-native"
install -m 0755 "$ROOT/launcher/target/release/xenoblade-launcher" "$APPDIR/usr/bin/xenoblade-launcher"
install -m 0644 "$ROOT/packaging/xenoblade-launcher.desktop" \
    "$APPDIR/usr/share/applications/xenoblade-launcher.desktop"
install -m 0644 "$ROOT/packaging/xenoblade-launcher.png" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps/xenoblade-launcher.png"
log "launcher icon: $(sha256sum "$ROOT/packaging/xenoblade-launcher.png" | cut -d' ' -f1) ($(stat -c %s "$ROOT/packaging/xenoblade-launcher.png") bytes)"
install -m 0644 "$HARNESS_ARCHIVE" \
    "$APPDIR/usr/share/xenoblade-launcher/shader-harness/$HARNESS_NAME"
install -m 0644 "$BUNDLED_MANIFEST" \
    "$APPDIR/usr/share/xenoblade-launcher/shader-harness/$MANIFEST_NAME"
# Licence notices. The runtime-native tree carries its own notices and vendored licence texts; the
# launcher, the harness and the assets need the root notices and the harness licence directory.
install -m 0644 "$ROOT/LICENSE" "$APPDIR/usr/share/xenoblade-launcher/LICENSE"
install -m 0644 "$ROOT/THIRD_PARTY_NOTICES.md" \
    "$APPDIR/usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md"
install -d "$APPDIR/usr/share/xenoblade-launcher/shader-harness/licenses"
for license_file in "$ROOT"/shader-harness/licenses/*; do
    [[ -f "$license_file" ]] || continue
    install -m 0644 "$license_file" \
        "$APPDIR/usr/share/xenoblade-launcher/shader-harness/licenses/$(basename "$license_file")"
done

# The native Setup and Play paths execute the title build scripts from this source closure. Build
# products, test fixtures and VCS metadata are excluded; the managed runtime build directory and
# the game install live outside the read-only image.
tar -C "$ROOT" \
    --exclude='runtime-native/build' \
    --exclude='runtime-native/tests' \
    --exclude='runtime-native/assets' \
    --exclude='*/__pycache__' \
    --exclude='*.pyc' \
    --exclude='*.o' \
    --exclude='*.a' \
    --exclude='*.so' \
    --exclude='.git' \
    -cf - runtime-native | tar -C "$APPDIR/usr/share/xenoblade-launcher" -xf -

RUNTIME_DIGEST="$(
    cd "$APPDIR/usr/share/xenoblade-launcher/runtime-native" && \
    find . -type f -print0 | LC_ALL=C sort -z | \
    while IFS= read -r -d '' file; do
        printf '%s  %s\n' "$(sha256sum "$file" | cut -d' ' -f1)" "${file#./}"
    done | sha256sum | cut -d' ' -f1
)"
LAUNCHER_SHA256="$(sha256sum "$APPDIR/usr/bin/xenoblade-launcher" | cut -d' ' -f1)"
LICENSE_SHA256="$(sha256sum "$APPDIR/usr/share/xenoblade-launcher/LICENSE" | cut -d' ' -f1)"
NOTICES_SHA256="$(sha256sum "$APPDIR/usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md" | cut -d' ' -f1)"
HARNESS_LICENSES_DIGEST="$(
    cd "$APPDIR/usr/share/xenoblade-launcher/shader-harness/licenses" && \
    find . -type f -print0 | LC_ALL=C sort -z | \
    while IFS= read -r -d '' file; do
        printf '%s  %s\n' "$(sha256sum "$file" | cut -d' ' -f1)" "${file#./}"
    done | sha256sum | cut -d' ' -f1
)"
cat >"$APPDIR/usr/share/xenoblade-launcher/manifest.json" <<EOF
{
  "schema": 1,
  "version": "$VERSION",
  "platform": "linux-x86_64",
  "launcher": {
    "path": "usr/bin/xenoblade-launcher",
    "sha256": "$LAUNCHER_SHA256"
  },
  "shader_harness": {
    "version": "$HARNESS_VERSION",
    "contract": $HARNESS_CONTRACT,
    "archive": "usr/share/xenoblade-launcher/shader-harness/$HARNESS_NAME",
    "archive_sha256": "$HARNESS_ARCHIVE_SHA256",
    "manifest": "usr/share/xenoblade-launcher/shader-harness/$MANIFEST_NAME",
    "manifest_sha256": "$HARNESS_MANIFEST_SHA256",
    "source_digest": "$SOURCE_DIGEST"
  },
  "runtime_sources": {
    "path": "usr/share/xenoblade-launcher/runtime-native",
    "digest": "$RUNTIME_DIGEST"
  },
  "notices": {
    "license": {
      "path": "usr/share/xenoblade-launcher/LICENSE",
      "sha256": "$LICENSE_SHA256"
    },
    "third_party": {
      "path": "usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md",
      "sha256": "$NOTICES_SHA256"
    },
    "shader_harness_licenses": {
      "path": "usr/share/xenoblade-launcher/shader-harness/licenses",
      "digest": "$HARNESS_LICENSES_DIGEST"
    },
    "runtime_native": {
      "license": "usr/share/xenoblade-launcher/runtime-native/LICENSE",
      "third_party": "usr/share/xenoblade-launcher/runtime-native/THIRD_PARTY_NOTICES.md"
    }
  }
}
EOF

ln -sfn usr/bin/xenoblade-launcher "$APPDIR/AppRun"
ln -sfn usr/share/applications/xenoblade-launcher.desktop "$APPDIR/xenoblade-launcher.desktop"
ln -sfn usr/share/icons/hicolor/256x256/apps/xenoblade-launcher.png "$APPDIR/xenoblade-launcher.png"

TOOL="${APPIMAGETOOL:-}"
DOWNLOADED_TOOL=0
if [[ -z "$TOOL" ]]; then
    if command -v appimagetool >/dev/null 2>&1; then
        TOOL="$(command -v appimagetool)"
        log "using the installed appimagetool at $TOOL"
    else
        cache="${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/tools"
        mkdir -p "$cache"
        TOOL="$cache/appimagetool-x86_64.AppImage"
        DOWNLOADED_TOOL=1
        if [[ ! -f "$TOOL" ]]; then
            log "downloading appimagetool into the managed tool cache"
            curl -fsSL --proto '=https' --tlsv1.2 -o "$TOOL.tmp" \
                https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
            actual="$(sha256sum "$TOOL.tmp" | cut -d' ' -f1)"
            [[ "$actual" == "$APPIMAGETOOL_SHA256" ]] || die "appimagetool SHA-256 mismatch: $actual"
            mv "$TOOL.tmp" "$TOOL"
        fi
    fi
fi
chmod +x "$TOOL"
if [[ "$DOWNLOADED_TOOL" -eq 1 ]]; then
    actual="$(sha256sum "$TOOL" | cut -d' ' -f1)"
    [[ "$actual" == "$APPIMAGETOOL_SHA256" ]] || die "appimagetool SHA-256 mismatch: $actual"
fi

image="$OUT/Xenoblade-Recomp-Launcher-${VERSION}-x86_64.AppImage"
log "creating $image"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$TOOL" --no-appstream "$APPDIR" "$image"
[[ -f "$image" ]] || die "appimagetool did not create the image"

# Verify the image can be extracted and that its payload is the expected one before reporting it.
verify="$OUT/extract-check"
rm -rf "$verify"
mkdir -p "$verify"
(cd "$verify" && "$image" --appimage-extract >/dev/null)
[[ -x "$verify/squashfs-root/usr/bin/xenoblade-launcher" ]] || die "AppImage payload is missing the launcher"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/shader-harness/$HARNESS_NAME" ]] || \
    die "AppImage payload is missing the shader harness"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/shader-harness/$MANIFEST_NAME" ]] || \
    die "AppImage payload is missing the shader-harness manifest"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/LICENSE" ]] || \
    die "AppImage payload is missing the licence"
[[ "$(sha256sum "$verify/squashfs-root/usr/share/xenoblade-launcher/LICENSE" | cut -d' ' -f1)" == "$LICENSE_SHA256" ]] || \
    die "AppImage licence does not match the packaged identity"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md" ]] || \
    die "AppImage payload is missing the third-party notices"
[[ "$(sha256sum "$verify/squashfs-root/usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md" | cut -d' ' -f1)" == "$NOTICES_SHA256" ]] || \
    die "AppImage third-party notices do not match the packaged identity"
[[ -d "$verify/squashfs-root/usr/share/xenoblade-launcher/shader-harness/licenses" ]] || \
    die "AppImage payload is missing the shader-harness licence texts"
verify_licenses_digest="$(
    cd "$verify/squashfs-root/usr/share/xenoblade-launcher/shader-harness/licenses" && \
    find . -type f -print0 | LC_ALL=C sort -z | \
    while IFS= read -r -d '' file; do
        printf '%s  %s\n' "$(sha256sum "$file" | cut -d' ' -f1)" "${file#./}"
    done | sha256sum | cut -d' ' -f1
)"
[[ "$verify_licenses_digest" == "$HARNESS_LICENSES_DIGEST" ]] || \
    die "AppImage shader-harness licence texts do not match the packaged identity"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/LICENSE" ]] || \
    die "AppImage payload is missing the runtime licence"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/THIRD_PARTY_NOTICES.md" ]] || \
    die "AppImage payload is missing the runtime third-party notices"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/targets/xc2ns2/native/build_native_boot.sh" ]] || \
    die "AppImage payload is missing the XC2 native build script"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/targets/xc3ns2/native/build_native_boot.sh" ]] || \
    die "AppImage payload is missing the XC3 native build script"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/targets/xc1de/native/build_native_boot.sh" ]] || \
    die "AppImage payload is missing the XB1 native build script"
[[ -f "$verify/squashfs-root/usr/share/xenoblade-launcher/runtime-native/targets/xcxns2/native/build_native_boot.sh" ]] || \
    die "AppImage payload is missing the XBX native build script"
verify_harness_bundle \
    "$verify/squashfs-root/usr/share/xenoblade-launcher/shader-harness/$HARNESS_NAME" \
    "" "$HARNESS_VERSION" >/dev/null || die "the harness inside the AppImage failed verification"
unexpected="$(find "$verify/squashfs-root" -mindepth 1 -maxdepth 1 \
    ! -name usr ! -name AppRun ! -name .DirIcon ! -name xenoblade-launcher.desktop ! -name xenoblade-launcher.png)"
[[ -z "$unexpected" ]] || die "AppImage payload has unexpected root entries: $unexpected"
[[ ! -e "$verify/squashfs-root/.local" ]] || die "AppImage payload contains a private workspace"
rm -rf "$verify"

# The distribution tarball around the image must not record the build account's uid and gid.
DIST_ARCHIVE="$OUT/Xenoblade-Recomp-Launcher-${VERSION}-x86_64.tar.zst"
log "creating $DIST_ARCHIVE"
rm -f "$DIST_ARCHIVE"
(cd "$OUT" && tar --sort=name --mtime='2026-01-01 00:00:00Z' \
    --owner=0 --group=0 --numeric-owner --zstd -cf "$DIST_ARCHIVE" "$(basename "$image")")
bad_member="$(tar --numeric-owner --zstd -tvf "$DIST_ARCHIVE" |
    awk '$2 != "0/0" { print; exit }')"
[[ -z "$bad_member" ]] || die "the distribution archive records a non-root owner: $bad_member"
DIST_SHA256="$(sha256sum "$DIST_ARCHIVE" | cut -d' ' -f1)"
printf '%s  %s\n' "$DIST_SHA256" "$(basename "$DIST_ARCHIVE")" >"$DIST_ARCHIVE.sha256"

# The image checksum is a property of this package, so it is written after the image exists.
IMAGE_SHA256="$(sha256sum "$image" | cut -d' ' -f1)"
printf '%s  %s\n' "$IMAGE_SHA256" "$(basename "$image")" >"$image.sha256"
log "image: $image"
log "sha256: $IMAGE_SHA256"
log "size: $(stat -c %s "$image") bytes"
log "distribution archive: $DIST_ARCHIVE"
log "distribution archive sha256: $DIST_SHA256"
log "extracted payload verified"
