#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hermetic tests for the canonical native build identity: full hashes, rooted labels, platform
# namespace, canonical lifter inputs, generated-source inventories, depfile parsing, symlinks,
# relocation, archive membership, primary-marker precedence and the four builder wirings.
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED="$(cd "$HERE/.." && pwd)"
LIB="$SHARED/codegen_signature.sh"
WRITER="$SHARED/write_build_identity.py"
REPO_TARGETS="$(cd "$SHARED/.." && pwd)"
[[ -f "$LIB" && -f "$WRITER" && -f "$SHARED/build_identity_lib.py" ]] || {
    echo "missing shared build-identity files" >&2
    exit 2
}

WORK="$(mktemp -d "${TMPDIR:-/tmp}/nxrt-build-identity.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

# shellcheck source=../codegen_signature.sh
source "$LIB"
export NXRT_BUILD_PYTHON="${PYTHON:-python3}"

TESTS=0
fail() { printf 'FAIL %s\n%s\n' "$1" "${2:-}" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }

ROOT="$WORK/root with space"
RT="$ROOT/runtime-native"
INSTALL="$ROOT/install"
RB="$ROOT/runtime build"
mkdir -p "$RT/recomp/include/nxrecomp" "$RT/include/nxrt" "$RT/helpers/deep" \
    "$INSTALL/build/lift/main" "$INSTALL/build/lift/sdk" "$INSTALL/work/native/logs" \
    "$INSTALL/build" "$INSTALL/work/native/obj/boot" "$WORK/tools"
printf '#pragma once\n// context\n' >"$RT/recomp/include/nxrecomp/ctx.h"
printf '#pragma once\n// public\n' >"$RT/include/nxrt/public.h"
printf 'patch-v1\n' >"$RT/title.diff"
printf '#pragma once\n// helper\n' >"$RT/helpers/deep/helper.h"
ln -s deep/helper.h "$RT/helpers/link.h"
printf '// generated main\n' >"$INSTALL/build/lift/main/c_0000.cpp"
printf '// main header\n' >"$INSTALL/build/lift/main/funcs.h"
printf '// generated sdk\n' >"$INSTALL/build/lift/sdk/c_0000.cpp"
printf '#define NXRECOMP_ABI_VERSION 3\n' >"$RT/recomp/include/nxrecomp/ctx.h.abi"

VERSION_FILE="$WORK/compiler.version"
MACHINE_FILE="$WORK/compiler.machine"
MACRO_FILE="$WORK/compiler.macros"
printf 'fixture-clang 23.1.7\n' >"$VERSION_FILE"
printf 'x86_64-unknown-linux-gnu\n' >"$MACHINE_FILE"
printf '#define __x86_64__ 1\n#define __LP64__ 1\n' >"$MACRO_FILE"
CXX="$WORK/tools/fake-cxx"
cat >"$CXX" <<'SH'
#!/usr/bin/env bash
case "${1:-}" in
  --version) cat "$FAKE_VERSION_FILE" ;;
  -dumpmachine) cat "$FAKE_MACHINE_FILE" ;;
  -dM) cat "$FAKE_MACRO_FILE" ;;
  *) exit 0 ;;
esac
SH
chmod +x "$CXX"
export FAKE_VERSION_FILE="$VERSION_FILE" FAKE_MACHINE_FILE="$MACHINE_FILE" FAKE_MACRO_FILE="$MACRO_FILE"

LIFTER="$INSTALL/work/native/logs/lift-records.json"
cat >"$LIFTER" <<'JSON'
{
  "producer": "runtime-native/targets/xc3ns2/native/lift_native.py",
  "bucket": "0x40000",
  "lifter": "lifter-v1",
  "modules": {
    "main": {"input": "input-main", "reused": false, "seconds": 1.2, "files": 3},
    "sdk": {"input": "input-sdk", "reused": true, "seconds": 0.4, "files": 2}
  }
}
JSON
PROV="$INSTALL/work/native/logs/lift-provenance.json"
FLAGS=(-std=c++20 -O1 -w -ffp-contract=off -mcx16)
DEFS=(-DFOO=1 '-DBAR="x y"')
INCS=(-I"$RT/include" -I"$RT/recomp/include" -isystem /usr/include/opus)
EXTRA_FILES=("$RT/title.diff")
EXTRA_ROOTS=("$RT/helpers")
PROFILE=none
LIFTER_KIND=records

make_ctx() {
    local out="$1"
    local -a args=(context --title xc2ns2 --rt "$RT" --install "$INSTALL" --runtime-build "$RB"
        --compiler "$CXX" "--profile=$PROFILE" --lifter-record "$LIFTER" --lifter-kind "$LIFTER_KIND"
        --generated-root "$INSTALL/build/lift" --provenance "$PROV")
    local item
    for item in "${FLAGS[@]}"; do args+=("--flag=$item"); done
    for item in "${DEFS[@]}"; do args+=("--define=$item"); done
    for item in "${INCS[@]}"; do args+=("--include=$item"); done
    for item in "${EXTRA_FILES[@]}"; do args+=("--extra-file=$item"); done
    for item in "${EXTRA_ROOTS[@]}"; do args+=("--extra-header-root=$item"); done
    args+=(--module main --module sdk)
    identity_tool "${args[@]}" --out "$out"
}
field() { identity_tool field --file "$1" --key "$2"; }
make_ctx "$WORK/base.json"
BASE_LIFT="$(field "$WORK/base.json" lift_action.signature)"
BASE_BOOT="$(field "$WORK/base.json" compile_actions.boot.signature)"
BASE_MAIN="$(field "$WORK/base.json" compile_actions.modules.main.identity)"
BASE_SDK="$(field "$WORK/base.json" compile_actions.modules.sdk.identity)"
BASE_GEN="$(field "$WORK/base.json" generated_sources.modules.main.digest)"

[[ "$BASE_LIFT" =~ ^[0-9a-f]{64}$ && "$BASE_BOOT" =~ ^[0-9a-f]{64}$ && "$BASE_MAIN" =~ ^[0-9a-f]{64}$ ]] ||
    fail "identities are full 64-hex hashes" "$BASE_LIFT $BASE_BOOT"
[[ "$BASE_GEN" =~ ^[0-9a-f]{64}$ ]] || fail "generated inventory digest is full" "$BASE_GEN"
[[ "$(field "$WORK/base.json" platform_namespace)" == "linux-elf" ]] || fail "platform namespace"
python3 -B - "$WORK/base.json" "$ROOT" <<'PY' || fail "identity specs carry rooted labels, not absolute paths"
import json, sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
root = sys.argv[2]
blob = json.dumps({"compile": doc["compile_actions"], "generated": doc["generated_sources"], "lifter": doc["lifter_inputs"]})
assert root not in blob, "absolute root leaked into canonical identity"
assert "repo/runtime-native/recomp/include" in json.dumps(doc["compile_actions"])
assert "install/build/lift/main" in json.dumps(doc["generated_sources"])
PY
make_ctx "$WORK/base2.json"
[[ "$(field "$WORK/base2.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "stable lift signature"
[[ "$(field "$WORK/base2.json" compile_actions.boot.signature)" == "$BASE_BOOT" ]] || fail "stable boot signature"
ok "full hashes, rooted labels, platform namespace and stable contexts"

# Flags, defines and include order.
MOD=("${FLAGS[@]/-O1/-O2}")
FLAGS=("${MOD[@]}")
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" != "$BASE_LIFT" ]] || fail "flag value change"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "flag value boot"
FLAGS=(-std=c++20 -O1 -w -ffp-contract=off -mcx16)
DEFS=(-DFOO=2 '-DBAR="x y"')
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "define change"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "boot define changed lift action"
DEFS=(-DFOO=1 '-DBAR="x y"')
INCS=(-I"$RT/recomp/include" -I"$RT/include" -isystem /usr/include/opus)
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "include order boot"
INCS=(-I"$RT/include" -I"$RT/recomp/include" -isystem /usr/include/opus)
FLAGS=(-std=c++20 -O1 -w -ffp-contract=off -mcx16)
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "restore flags/defs/includes"
ok "ordered flags and defines change the boot action, defines stay out of the lift action and include order changes the boot action"

# Compiler identity, path normalisation and installer relocation.
printf 'fixture-clang 23.1.8\n' >"$VERSION_FILE"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "compiler version change"
printf 'fixture-clang 23.1.7\ninstalled at /opt/compiler-a/lib\n' >"$VERSION_FILE"
make_ctx "$WORK/a.json"
printf 'fixture-clang 23.1.7\ninstalled at /srv/compiler-b/lib\n' >"$VERSION_FILE"
make_ctx "$WORK/b.json"
[[ "$(field "$WORK/a.json" compile_actions.boot.signature)" == "$(field "$WORK/b.json" compile_actions.boot.signature)" ]] ||
    fail "compiler version install path normalisation"
printf 'aarch64-unknown-linux-gnu\n' >"$MACHINE_FILE"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$(field "$WORK/a.json" compile_actions.boot.signature)" ]] ||
    fail "target machine change"
printf 'x86_64-unknown-linux-gnu\n' >"$MACHINE_FILE"
printf '#define __aarch64__ 1\n#define __LP64__ 1\n' >"$MACRO_FILE"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$(field "$WORK/a.json" compile_actions.boot.signature)" ]] ||
    fail "ISA/ABI macro change"
printf '#define __x86_64__ 1\n#define __LP64__ 1\n' >"$MACRO_FILE"
printf 'fixture-clang 23.1.7\n' >"$VERSION_FILE"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" == "$BASE_BOOT" ]] || fail "compiler restore"
ok "compiler version, target, ISA/ABI macros and installer paths are fingerprinted"

# Helper headers, extra header roots, symlinks, title files and profile.
printf '#pragma once\n// edited\n' >"$RT/recomp/include/nxrecomp/ctx.h"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "helper header edit"
printf '#pragma once\n// context\n' >"$RT/recomp/include/nxrecomp/ctx.h"
printf '#pragma once\n// helper edited\n' >"$RT/helpers/deep/helper.h"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" != "$BASE_BOOT" ]] || fail "symlink target edit"
printf '#pragma once\n// helper\n' >"$RT/helpers/deep/helper.h"
printf 'patch-v2\n' >"$RT/title.diff"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" != "$BASE_LIFT" ]] || fail "title extra file edit"
[[ "$(field "$WORK/m.json" compile_actions.boot.signature)" == "$BASE_BOOT" ]] || fail "title file changed boot signature"
printf 'patch-v1\n' >"$RT/title.diff"
PROFILE=pgo:keep
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" != "$BASE_LIFT" ]] || fail "profile change"
PROFILE=none
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "profile restore"
ok "helper headers, symlink targets, title files and profile participate in the identity"

# Canonical lifter inputs exclude elapsed time, reuse status and unrelated manifest fields.
python3 -B - "$LIFTER" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["producer"] = "unrelated-producer"
d["lifter"] = "lifter-v1"
d["modules"]["main"]["reused"] = True
d["modules"]["main"]["seconds"] = 99.5
d["modules"]["main"]["files"] = 77
d["modules"]["main"]["functions"] = 5
d["modules"]["sdk"]["input"] = "input-sdk"
d["extra"] = {"self_signature": "ignored"}
json.dump(d, open(p, "w", encoding="utf-8"), sort_keys=False)
PY
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "timing/reuse metadata changed lift signature"
[[ "$(field "$WORK/m.json" compile_actions.modules.main.identity)" == "$BASE_MAIN" ]] || fail "timing/reuse metadata changed module identity"
python3 -B - "$LIFTER" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["lifter"] = "lifter-v2"
json.dump(d, open(p, "w", encoding="utf-8"), indent=2, sort_keys=True)
PY
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" != "$BASE_LIFT" ]] || fail "lifter package change"
[[ "$(field "$WORK/m.json" compile_actions.modules.main.identity)" != "$BASE_MAIN" ]] || fail "lifter package module change"
[[ "$(field "$WORK/m.json" compile_actions.modules.sdk.identity)" != "$BASE_SDK" ]] || fail "lifter package sdk change"
python3 -B - "$LIFTER" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["lifter"] = "lifter-v1"
d["modules"]["main"]["input"] = "input-main-changed"
json.dump(d, open(p, "w", encoding="utf-8"), sort_keys=True)
PY
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "module input changed global lift signature"
[[ "$(field "$WORK/m.json" compile_actions.modules.main.identity)" != "$BASE_MAIN" ]] || fail "module input did not change main"
[[ "$(field "$WORK/m.json" compile_actions.modules.sdk.identity)" == "$BASE_SDK" ]] || fail "module input changed sdk"
# XB2 manifest lift extraction ignores unrelated fields and self-signatures.
printf '// generated main\n' >"$INSTALL/build/lift/main/c_0000.cpp"
printf '// main header\n' >"$INSTALL/build/lift/main/funcs.h"
cat >"$INSTALL/build/install-manifest.json" <<'JSON'
{
  "version": 1,
  "lift": {"tool": "tool-v1", "modules": {"main": "input-main", "sdk": "input-sdk"}},
  "link": "link-one",
  "abi": {"sha256": "abi-one"},
  "artifact": {"sha256": "artifact-one"},
  "lift_reused_from": "record"
}
JSON
LIFTER="$INSTALL/build/install-manifest.json"
LIFTER_KIND=manifest
make_ctx "$WORK/manifest-a.json"
python3 -B - "$INSTALL/build/install-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["link"] = "link-two"
d["abi"]["sha256"] = "abi-two"
d["artifact"]["sha256"] = "artifact-two"
d["lift_reused_from"] = "other"
json.dump(d, open(p, "w", encoding="utf-8"), indent=2, sort_keys=True)
PY
make_ctx "$WORK/manifest-b.json"
[[ "$(field "$WORK/manifest-a.json" lift_action.signature)" == "$(field "$WORK/manifest-b.json" lift_action.signature)" ]] ||
    fail "unrelated manifest fields changed lift signature"
python3 -B - "$INSTALL/build/install-manifest.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["lift"]["modules"]["sdk"] = "input-sdk-changed"
json.dump(d, open(p, "w", encoding="utf-8"), indent=2, sort_keys=True)
PY
make_ctx "$WORK/manifest-c.json"
[[ "$(field "$WORK/manifest-c.json" lift_action.signature)" == "$(field "$WORK/manifest-a.json" lift_action.signature)" ]] ||
    fail "single manifest module input changed global signature"
[[ "$(field "$WORK/manifest-c.json" compile_actions.modules.sdk.identity)" != "$(field "$WORK/manifest-a.json" compile_actions.modules.sdk.identity)" ]] ||
    fail "manifest module input did not change sdk"
[[ "$(field "$WORK/manifest-c.json" compile_actions.modules.main.identity)" == "$(field "$WORK/manifest-a.json" compile_actions.modules.main.identity)" ]] ||
    fail "manifest module input changed main"
LIFTER="$INSTALL/work/native/logs/lift-records.json"
LIFTER_KIND=records
cat >"$LIFTER" <<'JSON'
{"lifter":"lifter-v1","bucket":"0x40000","modules":{"main":{"input":"input-main"},"sdk":{"input":"input-sdk"}}}
JSON
ok "canonical lifter inputs ignore timing/reuse/unrelated fields and stay per module"

# Generated-source inventory per module and relocation.
make_ctx "$WORK/base.json"
printf '// main changed\n' >"$INSTALL/build/lift/main/c_0000.cpp"
make_ctx "$WORK/m.json"
[[ "$(field "$WORK/m.json" generated_sources.modules.main.digest)" != "$BASE_GEN" ]] || fail "generated source digest"
[[ "$(field "$WORK/m.json" compile_actions.modules.main.identity)" != "$BASE_MAIN" ]] || fail "generated source module identity"
[[ "$(field "$WORK/m.json" compile_actions.modules.sdk.identity)" == "$BASE_SDK" ]] || fail "generated source leaked to sdk"
[[ "$(field "$WORK/m.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "generated source changed global lift signature"
printf '// generated main\n' >"$INSTALL/build/lift/main/c_0000.cpp"
MOVED="$WORK/moved root"
cp -a "$ROOT" "$MOVED"
OLD_RT="$RT"; OLD_INSTALL="$INSTALL"; OLD_RB="$RB"; OLD_EXTRA_FILES=("${EXTRA_FILES[@]}"); OLD_EXTRA_ROOTS=("${EXTRA_ROOTS[@]}"); OLD_LIFTER="$LIFTER"; OLD_PROV="$PROV"; OLD_INCS=("${INCS[@]}")
RT="$MOVED/runtime-native"; INSTALL="$MOVED/install"; RB="$MOVED/runtime build"
INCS=(-I"$RT/include" -I"$RT/recomp/include" -isystem /usr/include/opus)
EXTRA_FILES=("$RT/title.diff"); EXTRA_ROOTS=("$RT/helpers")
LIFTER="$INSTALL/work/native/logs/lift-records.json"; PROV="$INSTALL/work/native/logs/lift-provenance.json"
make_ctx "$WORK/moved.json"
[[ "$(field "$WORK/moved.json" lift_action.signature)" == "$BASE_LIFT" ]] || fail "relocated lift signature"
[[ "$(field "$WORK/moved.json" compile_actions.boot.signature)" == "$BASE_BOOT" ]] || fail "relocated boot signature"
[[ "$(field "$WORK/moved.json" generated_sources.modules.main.digest)" == "$BASE_GEN" ]] || fail "relocated generated digest"
RT="$OLD_RT"; INSTALL="$OLD_INSTALL"; RB="$OLD_RB"
EXTRA_FILES=("${OLD_EXTRA_FILES[@]}"); EXTRA_ROOTS=("${OLD_EXTRA_ROOTS[@]}"); LIFTER="$OLD_LIFTER"; PROV="$OLD_PROV"; INCS=("${OLD_INCS[@]}")
ok "generated-source inventory is per module and relocation preserves identities"

# Depfile parser: escaped spaces, escaped colons, continuations, drive letters and -MP lines.
python3 -B - "$SHARED" <<'PY' || fail "depfile parser"
import pathlib, sys, tempfile
sys.path.insert(0, sys.argv[1])
import build_identity_lib as BI
bs = chr(92)
nl = chr(10)
with tempfile.TemporaryDirectory() as tmp:
    root = pathlib.Path(tmp)
    dep = root / "a.d"
    dep.write_text(
        "C:" + bs + "build" + bs + "x.o: C:/inc/with" + bs + " space.h C:/src/file"
        + bs + ":name.h /tmp/plain.h " + bs + nl
        + "  /tmp/another.h" + nl
        + "C:/inc/with" + bs + " space.h:" + nl,
        encoding="utf-8",
    )
    status, prereqs, reason = BI.depfile_prereqs(dep)
    assert status == "ok", (status, reason)
    assert prereqs == ["C:/inc/with space.h", "C:/src/file:name.h", "/tmp/plain.h", "/tmp/another.h"], prereqs
    dep.write_text("x.o: /a/b" + nl)
    assert BI.depfile_prereqs(dep) == ("ok", ["/a/b"], "")
    dep.write_text("")
    assert BI.depfile_prereqs(dep)[0] == "malformed"
    missing = BI.depfile_prereqs(root / "missing.d")
    assert missing[0] == "missing"
PY
ok "depfile parsing handles spaces, colons, continuations, drive letters and -MP lines"

# Archive membership reports exact member names and hashes.
mkdir -p "$WORK/ar"
printf 'one\n' >"$WORK/ar/a.o"
printf 'two\n' >"$WORK/ar/b.o"
ar rcs "$WORK/ar/lib.a" "$WORK/ar/a.o" "$WORK/ar/b.o"
python3 -B - "$SHARED" "$WORK/ar" <<'PY' || fail "archive membership"
import hashlib, pathlib, sys
sys.path.insert(0, sys.argv[1])
import build_identity_lib as BI
root = pathlib.Path(sys.argv[2])
info = BI.parse_ar_archive(root / "lib.a")
assert info["status"] == "ok", info
members = {item["name"]: item["sha256"] for item in info["members"]}
assert set(members) == {"a.o", "b.o"}, members
assert members["a.o"] == hashlib.sha256((root / "a.o").read_bytes()).hexdigest()
(root / "a.o").unlink()
(root / "c.o").write_text("three\n", encoding="utf-8")
fresh = root / "fresh.a"
if fresh.exists():
    fresh.unlink()
import subprocess
subprocess.run(["ar", "rcs", str(fresh), str(root / "b.o"), str(root / "c.o")], check=True)
fresh_info = BI.parse_ar_archive(fresh)
assert sorted(item["name"] for item in fresh_info["members"]) == ["b.o", "c.o"]
PY
ok "archive membership records exact members and hashes"

# Primary marker precedence.
SIG="$WORK/lift.flags"
source "$LIB"
codegen_signature_stale "$SIG" "$BASE_LIFT" "$BASE_LIFT" && fail "missing primary with historical must reuse"
printf '%s\n' "0000000000000000000000000000000000000000000000000000000000000000" >"$SIG"
if codegen_signature_stale "$SIG" "$BASE_LIFT" "$BASE_LIFT"; then :; else fail "conflicting primary was overridden by historical identity"; fi
printf '%s\n' "$BASE_LIFT" >"$SIG"
codegen_signature_stale "$SIG" "$BASE_LIFT" && fail "matching primary must reuse"
: >"$SIG"
codegen_signature_stale "$SIG" "$BASE_LIFT" "$BASE_LIFT" || fail "empty primary must rebuild"
rm -f "$SIG"
ok "a conflicting primary marker is never overridden by a historical identity"

# Writer wiring in all four builders.
for t in xc1de xc2ns2 xc3ns2 xcxns2; do
    script="$REPO_TARGETS/$t/native/build_native_boot.sh"
    [[ -f "$script" ]] || fail "missing builder for $t"
    bash -n "$script" || fail "$t builder parses"
    for needle in 'codegen_signature.sh' 'identity_tool' 'write_build_identity.py' 'write-boot-marker' 'write-module-marker' 'write-lift-object-marker' 'identity_publish_generation' 'lift.flags' 'build-identity.json' 'check-boot-inputs' 'check-codegen-signature' 'NXRT_BUILD_PYTHON' '--stage-map' 'parallel_jobs.sh' 'nxrt_resolve_jobs' 'nxrt_run_task_scripts' '--build-identity' 'runtime_freshness.sh'; do
        grep -Fq -- "$needle" "$script" || fail "$t builder wiring" "missing: $needle"
    done
    if [[ "$t" != "xc2ns2" ]]; then
        grep -Fq -- 'write-provenance' "$script" || fail "$t builder wiring" "missing: write-provenance"
    fi
    if grep -nE '(^|[^A-Za-z0-9_])python3([^A-Za-z0-9_]|$)' "$script" >/dev/null; then
        fail "$t builder uses bare python3 instead of the managed interpreter"
    fi
    grep -Fq -- 'rm -f "$archive"' "$script" || fail "$t builder rebuilds archives fresh"
    ok "$t builder uses the canonical identity, markers, staging and publication"
done

echo "build identity test: $TESTS checks passed"
