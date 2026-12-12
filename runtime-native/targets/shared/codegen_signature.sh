# SPDX-License-Identifier: GPL-3.0-or-later
# Code-generation signature for the lifted translation units (XB2/XB3 native targets).
#
# Contract: a lifted object (`build/lift/<module>/*.cpp` -> `work/native/obj/lift/<module>/*.o`)
# records nothing about the flags or the `<nxrecomp/*.h>` revision that produced it. The per-source
# check (`[[ "$src" -ot "$obj" ]]`) cannot see either, so a FLAGS edit or a recomp-header edit would
# silently reuse objects the build no longer describes. The reference build keeps the same signature
# next to its objects (`leitoga/scripts/compile.sh`: `build/obj/.flags` = "-O2 <arch flags>
# <neon.h+fpexact.h hash>", a mismatch deletes every module's objects).
#
# This file is the shared implementation. It hashes the ordered flag list and *every* file under
# `recomp/include` (the lifted code's whole header closure, not just the two hot headers), with
# `LC_ALL=C` sorted, relative paths, so the digest is stable across checkouts, filesystems and
# archive/extract round trips.
#
# Usage, from a script that already knows the runtime root, the flag list and a writable object root:
#   source "$RT/targets/shared/codegen_signature.sh"
#   sig="$(codegen_signature "$RT" "${FLAGS[@]}")"
#   if codegen_signature_stale "$SIG_FILE" "$sig"; then ...delete the objects...; fi
#   ...compile...
#   printf '%s\n' "$sig" >"$SIG_FILE"     # only after a successful compile
#
# `codegen_signature_stale` returns 0 (rebuild) when no signature was recorded, or when the
# recorded signature differs. A missing record is never proof that the objects on disk were
# produced by the current flags/header closure: a tree built before the signature existed could
# have been compiled by an older flag set or an older `recomp/include`, and silently adopting it
# would bless stale code with the current identity. The caller therefore treats a missing record as
# stale (targeted regen) unless it can supply a *historical identity* (the signature a previous
# successful build recorded in `build/lift-state.json`), which `codegen_signature_stale` accepts as
# an alternative proof. Writing the signature after the compile keeps a failed build stale (the old
# signature survives, so the next run recompiles again).

# codegen_signature <runtime-root> [flags...] -> 16 hex chars on stdout
codegen_signature() {
    local rt="$1"
    shift
    {
        local f
        # One line per flag, in command-line order: `-O1` -> `-O2` must change the digest even
        # though both are two lines of the same length.
        for f in "$@"; do
            printf 'flag:%s\n' "$f"
        done
        # Relative paths and a C collation: the same tree at another absolute path yields the
        # same signature, and the order does not depend on the locale.
        if [[ -d "$rt/recomp/include" ]]; then
            (
                cd "$rt/recomp/include" || exit 1
                find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum
            ) || return 1
        fi
    } | sha256sum | cut -c1-16
}

# codegen_signature_stale <signature-file> <signature> [historical-signature]
#   0 = the objects must be recompiled; 1 = the recorded identity describes them.
#
# The primary record is the signature file beside the objects. When it is missing or unreadable,
# a *historical* signature (a previous successful build's record, e.g. the `codegen.signature`
# kept in `build/lift-state.json`) is accepted only when it equals the current signature. An
# empty third argument means "no historical identity", so a missing record is stale instead of
# being silently adopted. A literal `none` is treated the same way.
codegen_signature_stale() {
    local sig_file="$1" sig="$2" historic="${3:-}"
    [[ "$(head -n 1 "$sig_file" 2>/dev/null)" == "$sig" ]] && return 1
    [[ -n "$historic" && "$historic" != "none" && "$historic" == "$sig" ]] && return 1
    return 0
}
