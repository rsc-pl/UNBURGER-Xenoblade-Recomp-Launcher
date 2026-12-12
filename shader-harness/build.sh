#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Build the self-contained Linux x64 shader harness from the pinned sources in this directory.
#
# Usage:
#   ./build.sh [output-dir] [--force]
#
# The default output is `$XDG_CACHE_HOME/xenoblade-launcher/shader-harness/dist` (or the same path
# under `$HOME/.cache`), so a run leaves no generated file in the public source tree. The output
# directory receives the published harness plus `manifest.json`, which records the source identity,
# the SDK that produced it and the SHA-256 of every file. The launcher uses that manifest as the
# integrity and cache-compatibility contract; the archive hash of a rebuilt bundle is not an
# identity requirement.
#
# Any .NET 10 SDK is accepted. The requirement is the target framework, not one SDK patch level:
# 10.0.1xx, 10.0.2xx and 10.0.3xx all build the same source. A rebuild on another compatible SDK
# changes file metadata and debug paths, never the translator source identity recorded in the
# manifest.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
CACHE_ROOT="${XDG_CACHE_HOME:-${HOME:-.}/.cache}"
OUT="$CACHE_ROOT/xenoblade-launcher/shader-harness/dist"
ARTIFACTS="$CACHE_ROOT/xenoblade-launcher/shader-harness/artifacts"
FORCE=0
for arg in "$@"; do
    case "$arg" in
        --force) FORCE=1 ;;
        --help|-h)
            sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        -*)
            echo "error: unknown option $arg" >&2
            exit 2
            ;;
        *)
            OUT="$arg"
            ;;
    esac
done

HARNESS_VERSION="0.3.6-p18"
HARNESS_CONTRACT="1"
HARNESS_BUILD_PROFILE="release-portable-1"
RYUBING_COMMIT="a82350bb774f70fcbd41c9987bf67a3775409963"

# Prefer the SDK the machine already has. DOTNET_ROOT is an optional explicit override; when it
# does not point at a usable SDK, fall back to PATH instead of failing on an unrelated variable.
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
if [[ -z "$DOTNET" ]]; then
    cat >&2 <<'EOF'
error: the .NET 10 SDK was not found.

Install any .NET 10 SDK from https://dotnet.microsoft.com/download/dotnet/10.0 and put `dotnet`
on PATH, or set DOTNET_ROOT to an existing SDK installation. The harness is built with the SDK
only; the produced executable is self-contained and does not need .NET on the player's machine.
EOF
    exit 2
fi

VERSION="$("$DOTNET" --version 2>/dev/null || true)"
case "$VERSION" in
    10.*) ;;
    *)
        echo "error: .NET SDK 10 is required; found '${VERSION:-none}' at $DOTNET." >&2
        echo "       Install any .NET 10 SDK from https://dotnet.microsoft.com/download/dotnet/10.0 or set DOTNET_ROOT." >&2
        echo "       The harness does not require one exact patch release." >&2
        exit 2
        ;;
esac

# A stable source identity over the files that decide the translator. Build output, debug files
# and the generated manifest are excluded: they change between compatible rebuilds and would
# make equivalent builds look different. The digest covers the harness entry point, the Ampere
# decoder/front end, the patched translator closure and its package/source pins.
source_digest() {
    local files
    files="$(mktemp "${TMPDIR:-/tmp}/xc2-harness-files.XXXXXX")"
    (
        cd "$HERE"
        find harness ampere third_party -type f \
            ! -path '*/bin/*' ! -path '*/obj/*' ! -path '*/TestResults/*' \
            ! -name '*.user' ! -name '*.suo' -print0 \
            | LC_ALL=C sort -z \
            | while IFS= read -r -d '' file; do
                printf '%s  %s\n' "$(sha256sum "$file" | cut -d' ' -f1)" "${file#./}"
            done
    ) >"$files"
    local digest
    digest="$(sha256sum "$files" | cut -d' ' -f1)"
    rm -f "$files"
    printf '%s' "$digest"
}

DIGEST="$(source_digest)"

manifest_matches() {
    [[ -f "$OUT/manifest.json" ]] || return 1
    local recorded_digest recorded_sdk recorded_version executable
    recorded_digest="$(sed -n 's/.*"source_digest": "\([^"]*\)".*/\1/p' "$OUT/manifest.json" | head -n1)"
    recorded_sdk="$(sed -n 's/.*"sdk": "\([^"]*\)".*/\1/p' "$OUT/manifest.json" | head -n1)"
    recorded_version="$(sed -n 's/.*"version": "\([^"]*\)".*/\1/p' "$OUT/manifest.json" | head -n1)"
    recorded_profile="$(sed -n 's/.*"build_profile": "\([^"]*\)".*/\1/p' "$OUT/manifest.json" | head -n1)"
    executable="$(sed -n 's/.*"executable": "\([^"]*\)".*/\1/p' "$OUT/manifest.json" | head -n1)"
    [[ "$recorded_digest" == "$DIGEST" ]] || return 1
    [[ "$recorded_sdk" == "$VERSION" ]] || return 1
    [[ "$recorded_version" == "$HARNESS_VERSION" ]] || return 1
    [[ "$recorded_profile" == "$HARNESS_BUILD_PROFILE" ]] || return 1
    [[ -n "$executable" && -f "$OUT/$executable" ]] || return 1
    # Every recorded payload file must still be present and match its recorded size and SHA-256.
    # A missing, truncated or altered runtime file makes the publish unusable even when the
    # executable survived.
    python3 - "$OUT" "$OUT/manifest.json" <<'PY' >/dev/null 2>&1
import hashlib, json, os, sys
root, manifest = sys.argv[1], sys.argv[2]
data = json.load(open(manifest, encoding="utf-8"))
for entry in data.get("files", []):
    path = os.path.join(root, entry["path"])
    if not os.path.isfile(path) or os.path.getsize(path) != entry["size"]:
        raise SystemExit(1)
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != entry["sha256"]:
        raise SystemExit(1)
PY
}

if [[ "$FORCE" -eq 0 ]] && manifest_matches; then
    echo "shader harness: up to date (source $DIGEST, .NET $VERSION) -> $OUT"
    exit 0
fi

rm -rf "$OUT"
mkdir -p "$OUT"
echo "shader harness: .NET $VERSION -> $OUT"
# Keep every project's intermediate and binary output, including the harness's own projects, in the
# managed build root instead of the source tree.
export XC2_HARNESS_BUILD_ROOT="$ARTIFACTS"
# ArtifactsPath keeps every project's obj/bin, including the vendored Ryubing projects, in the
# managed cache. The public source tree therefore stays free of generated outputs and the source
# closure remains inspectable.
# The published assemblies carry their debug data inside the assembly, so a stack trace keeps a
# readable file and line while naming a neutral path. Two roots need mapping: the source tree and
# the managed build root, because the compiler records generated files from the build root as
# well. PathMap separates mappings with a comma, and a comma in a command-line property value is
# written as %2C, which MSBuild reads back as the separator.
"$DOTNET" publish "$HERE/harness/SpirvHarness.csproj" \
    -c Release -r linux-x64 --self-contained true \
    -p:ArtifactsPath="$ARTIFACTS" -p:GeneratePackageOnBuild=false \
    -p:Deterministic=true \
    -p:ContinuousIntegrationBuild=true \
    -p:DebugType=embedded \
    -p:DebugSymbols=true \
    -p:EmbedUntrackedSources=false \
    -p:PathMap="$HERE=/_/shader-harness%2C$ARTIFACTS=/_/harness-build" \
    -o "$OUT"

# A stale PDB from an earlier build in the same output directory would still name the host.
find "$OUT" -type f -name '*.pdb' -delete

verify_no_build_paths() {
    python3 - "$OUT" "$HERE" "${HOME:-}" "$ARTIFACTS" <<'PY'
import os, sys

out, source_root, home, build_root = sys.argv[1:5]

def forms(text):
    raw = text.encode()
    return [raw, raw.decode().encode("utf-16-le")]

# A neutral path is /_/shader-harness/... for the source tree and /_/harness-build/... for
# generated files. Any remaining absolute root means the mapping did not reach every assembly.
needles = []
for root in (source_root, build_root):
    if root:
        needles += forms(root)
needles += [b"/home/", b"/\x00h\x00o\x00m\x00e\x00/"]
repo = os.path.basename(os.path.dirname(source_root.rstrip(os.sep)))
if len(repo) >= 3:
    needles += forms(repo)
if home:
    needles += forms(home)
    user = os.path.basename(home.rstrip(os.sep))
    if len(user) >= 3:
        # Portable PDB string tables store path components with a leading length byte, so the
        # bare user name is invisible to a plain search. Cover both component forms.
        needles.append(bytes([len(user)]) + user.encode())
        needles.append(bytes([len(user), 0]) + user.encode("utf-16-le"))
bad = []
for dirpath, _dirnames, filenames in os.walk(out):
    for name in filenames:
        path = os.path.join(dirpath, name)
        with open(path, "rb") as handle:
            data = handle.read()
        for needle in needles:
            if needle and needle in data:
                bad.append((os.path.relpath(path, out), needle))
                break
if bad:
    for rel, needle in bad[:10]:
        print(f"{rel}: build path {needle!r}", file=sys.stderr)
    raise SystemExit(1)
PY
}

verify_no_build_paths || {
    echo "error: the published harness embeds a build-machine path" >&2
    exit 1
}

generate_manifest() {
    python3 - "$OUT" "$HARNESS_VERSION" "$HARNESS_CONTRACT" "$DIGEST" "$VERSION" \
        "$HARNESS_BUILD_PROFILE" "$RYUBING_COMMIT" <<'PY'
import hashlib, json, os, sys

out, version, contract, digest, sdk, profile, commit = sys.argv[1:8]
files = []
for dirpath, dirnames, filenames in os.walk(out):
    dirnames.sort()
    for name in sorted(filenames):
        if name == "manifest.json":
            continue
        path = os.path.join(dirpath, name)
        rel = os.path.relpath(path, out).replace(os.sep, "/")
        h = hashlib.sha256()
        with open(path, "rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                h.update(chunk)
        files.append({"path": rel, "size": os.path.getsize(path), "sha256": h.hexdigest()})
files.sort(key=lambda entry: entry["path"])
executable = next(entry for entry in files if entry["path"] == "spirv_harness")
manifest = {
    "schema": 1,
    "contract": int(contract),
    "version": version,
    "source_digest": digest,
    "sdk": sdk,
    "build_profile": profile,
    "framework": "net10.0",
    "runtime_identifier": "linux-x64",
    "ryubing_commit": commit,
    "executable": executable["path"],
    "executable_sha256": executable["sha256"],
    "files": files,
}
with open(os.path.join(out, "manifest.json"), "w", encoding="utf-8") as handle:
    json.dump(manifest, handle, indent=2, sort_keys=True)
    handle.write("\n")
print(f"manifest: {len(files)} files, executable {executable['sha256']}")
PY
}

generate_manifest
echo "built: $OUT/spirv_harness"
