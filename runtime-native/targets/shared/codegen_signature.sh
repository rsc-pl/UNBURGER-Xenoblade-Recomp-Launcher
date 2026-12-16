# SPDX-License-Identifier: GPL-3.0-or-later
# Code-generation identity for the lifted translation units and the boot translation units.
#
# Contract: a lifted object records nothing about the compiler, flags, defines, include order,
# helper headers, lifter inputs or generated sources that produced it. The canonical identity is
# computed once by build_identity_lib.py and shared by the build, the read-only diagnostics and
# the build-identity writer. Every digest is a full SHA-256 value and every recorded path is a
# rooted label with a platform namespace.
#
# `compile_signature` is the shared boot compile action: compiler, target ISA/ABI macros, ordered
# flags, ordered defines, ordered includes, helper headers and profile. `codegen_signature` is
# the lifted-object action: the lift compile action plus the title/lifter extra files and the
# lifter package identity (timing, reuse status and unrelated manifest fields are excluded).
# `generated_source_identity` is the full inventory digest of one module's generated sources and
# headers. `generated_source_inventory` exposes the full file list and digest as JSON.
#
# `codegen_signature_stale` returns 0 (rebuild) when the primary marker is missing, empty or
# different. An existing primary marker is authoritative: a historical identity never overrides
# a conflicting primary marker. A historical identity is accepted only when the primary marker
# is absent and the caller has verified the object generation independently.
# Generated-source provenance is independent of these compile markers: unchanged lifter
# inputs or a rewritten marker record the bytes observed, never that they came from the
# declared inputs. Only verified-complete or verified-reproduced modules are fresh-reuse
# eligible; isolated modules require re-derivation proof or a complete record before adoption.
#
# Usage:
#   source "$RT/targets/shared/codegen_signature.sh"
#   sig="$(codegen_signature "$RT" "${FLAGS[@]}")"       # full SHA-256
#   codegen_write_context "$out.json" "${CONTEXT_ARGS[@]}"
#   field="$(codegen_context_field "$out.json" lift_action.signature)"

CODEGEN_SIGNATURE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CODEGEN_IDENTITY_LIB="$CODEGEN_SIGNATURE_DIR/build_identity_lib.py"

# The managed interpreter exported by the builders; direct shell callers and hermetic tests may
# override it explicitly.
codegen_python() {
    printf '%s\n' "${NXRT_BUILD_PYTHON:-${CODEGEN_PYTHON:-python3}}"
}

codegen_py() {
    "$(codegen_python)" -B "$CODEGEN_IDENTITY_LIB" "$@"
}

identity_tool() {
    codegen_py "$@"
}

identity_field() {
    codegen_py field --file "$1" --key "$2"
}

codegen_compiler() {
    printf '%s\n' "${CODEGEN_CXX:-${CXX:-clang++}}"
}

codegen_compiler_identity_lines() {
    local cxx
    cxx="$(codegen_compiler)"
    printf 'compiler-name:%s\n' "$(basename -- "$cxx")"
    if command -v -- "$cxx" >/dev/null 2>&1; then
        "$cxx" --version 2>/dev/null | LC_ALL=C sed -e 's/\r$//' | head -n 8 || true
        printf 'compiler-target:'
        "$cxx" -dumpmachine 2>/dev/null | LC_ALL=C head -n 1 || true
        printf 'compiler-isa-abi-macros:'
        "$cxx" -dM -E -x c++ /dev/null 2>/dev/null | LC_ALL=C sort | sha256sum | cut -d' ' -f1 || true
    else
        printf 'compiler-unavailable\n'
    fi
    printf 'host-machine:%s\n' "$(uname -m 2>/dev/null || printf unknown)"
    printf 'host-abi-bits:%s\n' "$(getconf LONG_BIT 2>/dev/null || printf unknown)"
}

codegen_stable_path() {
    local rt="$1" path="$2" root
    root="$(cd "$rt/.." && pwd -P 2>/dev/null || true)"
    if [[ -n "$root" && "$path" == "$root/"* ]]; then
        printf '%s' "${path#"$root"/}"
    else
        printf 'external/%s' "$(basename -- "$path")"
    fi
}

codegen_tree_lines() {
    local base="$1" label="$2"
    [[ -d "$base" ]] || return 0
    (
        cd "$base" || exit 1
        find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum | sed "s#  \./#  $label/#"
    ) || return 1
}

codegen_extra_file_lines() {
    local rt="$1" list="${2:-}" path label
    [[ -n "$list" ]] || return 0
    while IFS= read -r path; do
        [[ -n "$path" ]] || continue
        label="$(codegen_stable_path "$rt" "$path")"
        if [[ -f "$path" ]]; then
            printf 'extra:%s:%s\n' "$label" "$(sha256sum -- "$path" | cut -d' ' -f1)"
        else
            printf 'extra:%s:missing\n' "$label"
        fi
    done <<<"$list"
}

codegen_extra_header_lines() {
    local rt="$1" list="${2:-}" root label n=0
    [[ -n "$list" ]] || return 0
    while IFS= read -r root; do
        [[ -n "$root" && -d "$root" ]] || continue
        n=$((n + 1))
        label="$(codegen_stable_path "$rt" "$root")"
        [[ -n "$label" ]] || label="root$n"
        codegen_tree_lines "$root" "$label" || return 1
    done <<<"$list"
}

_newline_args() {
    local text="${1:-}" line
    [[ -n "$text" ]] || return 0
    while IFS= read -r line; do
        [[ -n "$line" ]] && printf '%s\n' "$line"
    done <<<"$text"
}

# compile_signature <runtime-root> [flags...] -> full SHA-256 on stdout.
# The caller may export CODEGEN_CXX, CODEGEN_INSTALL, CODEGEN_RUNTIME_BUILD, CODEGEN_TITLE,
# CODEGEN_DEFINES, CODEGEN_INCLUDES, CODEGEN_EXTRA_HEADER_ROOTS and CODEGEN_PROFILE_IDENTITY as
# newline-separated argument lists.
compile_signature() {
    local rt="$1"
    shift
    local -a args=(signature --kind boot --rt "$rt" --compiler "$(codegen_compiler)")
    args+=(--install "${CODEGEN_INSTALL:-$(cd "$rt/.." && pwd)}")
    [[ -n "${CODEGEN_RUNTIME_BUILD:-}" ]] && args+=(--runtime-build "$CODEGEN_RUNTIME_BUILD")
    [[ -n "${CODEGEN_TITLE:-}" ]] && args+=(--title "$CODEGEN_TITLE")
    local f line
    for f in "$@"; do args+=(--flag="$f"); done
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--define="$line"); done < <(_newline_args "${CODEGEN_DEFINES:-}")
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--include="$line"); done < <(_newline_args "${CODEGEN_INCLUDES:-}")
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--extra-header-root="$line"); done < <(_newline_args "${CODEGEN_EXTRA_HEADER_ROOTS:-}")
    args+=("--profile=${CODEGEN_PROFILE_IDENTITY:-none}")
    codegen_py "${args[@]}"
}

# codegen_signature <runtime-root> [flags...] -> full SHA-256 on stdout.
codegen_signature() {
    local rt="$1"
    shift
    local -a args=(signature --kind lift --rt "$rt" --compiler "$(codegen_compiler)")
    args+=(--install "${CODEGEN_INSTALL:-$(cd "$rt/.." && pwd)}")
    [[ -n "${CODEGEN_RUNTIME_BUILD:-}" ]] && args+=(--runtime-build "$CODEGEN_RUNTIME_BUILD")
    [[ -n "${CODEGEN_TITLE:-}" ]] && args+=(--title "$CODEGEN_TITLE")
    local f line
    for f in "$@"; do args+=(--flag="$f"); done
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--define="$line"); done < <(_newline_args "${CODEGEN_DEFINES:-}")
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--include="$line"); done < <(_newline_args "${CODEGEN_INCLUDES:-}")
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--extra-file="$line"); done < <(_newline_args "${CODEGEN_EXTRA_FILES:-}")
    while IFS= read -r line; do [[ -n "$line" ]] && args+=(--extra-header-root="$line"); done < <(_newline_args "${CODEGEN_EXTRA_HEADER_ROOTS:-}")
    args+=("--profile=${CODEGEN_PROFILE_IDENTITY:-none}")
    [[ -n "${CODEGEN_LIFTER_RECORD:-}" ]] && args+=("--lifter-record=$CODEGEN_LIFTER_RECORD")
    args+=("--lifter-kind=${CODEGEN_LIFTER_KIND:-records}")
    codegen_py "${args[@]}"
}

# generated_source_inventory <module-source-directory> -> canonical JSON inventory document.
generated_source_inventory() {
    local dir="$1"
    codegen_py inventory --dir "$dir" --query json
}

# generated_source_identity <module-source-directory> -> full SHA-256 inventory digest.
generated_source_identity() {
    local dir="$1"
    [[ -d "$dir" ]] || { printf 'missing\n'; return 1; }
    codegen_py inventory --dir "$dir" --query digest
}

# codegen_write_context <out.json> [context arguments...]
codegen_write_context() {
    local out="$1"
    shift
    codegen_py context --out "$out" "$@"
}

# codegen_context_field <context.json> <dotted.key>
codegen_context_field() {
    codegen_py field --file "$1" --key "$2"
}

# codegen_signature_stale <signature-file> <signature> [historical-signature]
#   0 = the objects must be recompiled; 1 = the recorded identity describes them.
codegen_signature_stale() {
    local sig_file="$1" sig="$2" historic="${3:-}" primary=""
    if [[ -f "$sig_file" ]]; then
        primary="$(head -n 1 "$sig_file" 2>/dev/null || true)"
        [[ -n "$primary" && "$primary" == "$sig" ]] && return 1
        return 0
    fi
    if [[ -n "$historic" && "$historic" != "none" && "$historic" == "$sig" ]]; then
        return 1
    fi
    return 0
}

# ---- builder staging helpers ----------------------------------------------------------------
identity_resolve_python() {
    local explicit="$1" install="$2" candidate
    candidate="${explicit:-$install/work/python-venv/bin/python}"
    if [[ ! -x "$candidate" ]]; then
        echo "missing managed Python interpreter: $candidate" >&2
        return 2
    fi
    printf '%s\n' "$candidate"
}

identity_build_lock() {
    local work="$1" lock
    lock="$work/native-build.lock"
    mkdir -p "$work" || return 2
    if ! exec 8>>"$lock"; then
        echo "cannot create the build lock $lock" >&2
        return 2
    fi
    if ! flock -w "${NXRT_BUILD_LOCK_WAIT:-1800}" 8; then
        echo "timed out waiting for the build lock $lock" >&2
        return 2
    fi
}

identity_prepare_stage() {
    local stage="$1"
    mkdir -p "$stage/install/build/native/lift" \
        "$stage/install/work/native/obj/boot" \
        "$stage/install/work/native/obj/lift"
}

identity_parse_reuse_tsv() {
    local file="$1" kind key val reason
    declare -gA DEC_LIFT_ALLOWED=() DEC_LIFT_PRIMARY=() DEC_LIFT_REASON=()
    declare -gA DEC_BOOT_ALLOWED=() DEC_BOOT_PRIMARY=() DEC_BOOT_REASON=()
    declare -gA DEC_MODULE_FRESH=() DEC_MODULE_REASON=()
    declare -gA DEC_MODULE_ARCHIVE_FRESH=() DEC_MODULE_ARCHIVE_REASON=()
    declare -gA DEC_BOOT_FRESH=() DEC_BOOT_REASON=()
    declare -gA DEC_LIFT_OBJECT_FRESH=() DEC_LIFT_OBJECT_REASON=()
    while IFS=$'\t' read -r kind key val reason; do
        case "$kind" in
            lift)
                case "$key" in
                    allowed) DEC_LIFT_ALLOWED[0]="$val"; DEC_LIFT_REASON[0]="$reason" ;;
                    primary) DEC_LIFT_PRIMARY[0]="$val" ;;
                esac
                ;;
            boot)
                case "$key" in
                    allowed) DEC_BOOT_ALLOWED[0]="$val"; DEC_BOOT_REASON[0]="$reason" ;;
                    primary) DEC_BOOT_PRIMARY[0]="$val" ;;
                esac
                ;;
            module)
                DEC_MODULE_FRESH["$key"]="$val"; DEC_MODULE_REASON["$key"]="$reason"
                ;;
            module_archive)
                DEC_MODULE_ARCHIVE_FRESH["$key"]="$val"; DEC_MODULE_ARCHIVE_REASON["$key"]="$reason"
                ;;
            boot_object)
                DEC_BOOT_FRESH["$key"]="$val"; DEC_BOOT_REASON["$key"]="$reason"
                ;;
            lift_object)
                DEC_LIFT_OBJECT_FRESH["$key"]="$val"; DEC_LIFT_OBJECT_REASON["$key"]="$reason"
                ;;
        esac
    done <"$file"
}

identity_provenance_verified() {
    local context="$1" status
    status="$(identity_field "$context" provenance.status 2>/dev/null || true)"
    case "$status" in
        verified-complete|verified-reproduced) return 0 ;;
        *) return 1 ;;
    esac
}

identity_check_provenance_status() {
    local context="$1" status
    status="$(identity_field "$context" provenance.status 2>/dev/null || true)"
    case "$status" in
        verified-complete|verified-reproduced)
            echo "-- provenance: $status (generated sources verified against the complete inventory or recorded re-derivation proof)"
            ;;
        *)
            echo "-- provenance: ${status:-missing} (generated sources are isolated; bytes observed, not authenticated; reuse requires re-derivation proof or a complete inventory)"
            return 1
            ;;
    esac
    return 0
}

identity_publish_generation() {
    local journal="$1" pointer="$2" state_file="$3"
    shift 3
    identity_tool publish --journal "$journal" --pointer "$pointer" --state-file "$state_file" "$@"
}
