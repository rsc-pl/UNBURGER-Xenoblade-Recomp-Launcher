# SPDX-License-Identifier: GPL-3.0-or-later
# Shared freshness contract for the two runtime archives `libnxrt.a` (nxrt) and
# `libnxrt_gfx.a` (nxrt_gfx). Sourced by all four native boot builders:
#
#   runtime-native/targets/xc1de/native/build_native_boot.sh
#   runtime-native/targets/xc2ns2/native/build_native_boot.sh
#   runtime-native/targets/xc3ns2/native/build_native_boot.sh
#   runtime-native/targets/xcxns2/native/build_native_boot.sh
#
# Source of truth is the configured CMake/Ninja build itself, not a hand-maintained input map:
#
#   * `ninja -t query <archive>` names the exact objects the link rule consumes.
#   * `ninja -t deps <object>...` reads `.ninja_deps` and returns each translation unit's real
#     transitive compiler prerequisites (its own source plus every header it included, system,
#     generated and project), as recorded by the compiler's `-MMD` depfile and stored by Ninja.
#
# A header therefore belongs to the target whose objects actually include it. A gfx-only header
# (e.g. `include/nxrt/frame_limiter.h`) is never compared against `libnxrt.a`; a header shared by
# both targets is compared against both. An archive only has to be newer than its own objects, so
# rebuilding one archive never forces the other one to get a newer timestamp.
#
# The named input set is still fingerprinted (names only, not contents): a compiler dependency
# graph cannot see an added/deleted/renamed file until CMake has regenerated, so a set change is a
# rebuild trigger on its own. The fingerprint is written, inside the caller's link lock, only
# after the archives were verified clean against Ninja's graph.
#
# The caller must set: RT, RUNTIME_BUILD, INPUT_FP_FILE.
#
# `runtime_input_stale` prints one line per reason and is empty exactly when no rebuild is needed.
# `runtime_inputs_verdict` sets:
#   RUNTIME_INPUT_FP            fingerprint of the named input set
#   RUNTIME_INPUT_STALE         newline-separated reasons (empty = fresh)
#   RUNTIME_INPUT_STALE_REASON  one-line summary (empty = fresh)

# The archives the native boot links, in the order both scripts use them.
RUNTIME_ARCHIVE_NAMES=(libnxrt.a libnxrt_gfx.a)

# Every named runtime input: source, public headers and the build description. `games/*` and
# `tests/*` are not part of these archives (the boot/adapter stage owns games/, the gfx test
# harness is not linked into the boot).
runtime_input_files() {
  local roots=()
  local p
  for p in "$RT/src" "$RT/include" "$RT/recomp/include" "$RT/cmake" "$RT/CMakeLists.txt"; do
    [[ -e "$p" ]] && roots+=("$p")
  done
  ((${#roots[@]} == 0)) && return 0
  find "${roots[@]}" -type f
}

# The objects `ninja` would hand to the archive link rule. Read from the configured build graph,
# so a stale object that is no longer part of the target cannot fail the check, and an object
# CMake added without a relink is still seen. Print nothing when the build graph is unavailable.
runtime_archive_objects() {
  local archive="$1"
  ninja -C "$RUNTIME_BUILD" -t query "$archive" 2>/dev/null \
    | awk '
        /^  input:/ { in_inputs = 1; next }
        in_inputs && /^  [^ ]/ { in_inputs = 0 }
        in_inputs && /^    / { p = $0; sub(/^    /, "", p); if (p ~ /\.o$/) print p }
      '
}

# Print why `$archive` is not up to date against Ninja's dependency graph; empty when it is.
# Read-only with respect to the archive directory (a scratch directory in TMPDIR is used for the
# joined dependency/mtime tables).
runtime_archive_stale() {
  local archive="$1" tmp
  local -a objs=()

  if [[ ! -f "$RUNTIME_BUILD/build.ninja" ]]; then
    printf 'no Ninja build information (%s/build.ninja is missing)\n' "$RUNTIME_BUILD"
    return 0
  fi
  if ! command -v ninja >/dev/null 2>&1; then
    printf 'ninja is not available, so the compiler dependency log cannot be read\n'
    return 0
  fi
  if [[ ! -f "$RUNTIME_BUILD/$archive" ]]; then
    printf 'archive %s is missing\n' "$archive"
    return 0
  fi

  mapfile -t objs < <(runtime_archive_objects "$archive")
  if ((${#objs[@]} == 0)); then
    printf 'archive %s has no object inputs in the Ninja build graph\n' "$archive"
    return 0
  fi

  tmp="$(mktemp -d "${TMPDIR:-/tmp}/nxrt-fresh.XXXXXX")" || {
    printf 'cannot create a temporary directory to read the Ninja dependency log\n'
    return 0
  }
  # Clean up on every return/abort path of this function.
  trap 'rm -rf "$tmp"' RETURN

  # O object, P object+prerequisite, N object without a deps entry, S object with stale deps.
  {
    printf 'O\t%s\n' "${objs[@]}"
    ninja -C "$RUNTIME_BUILD" -t deps "${objs[@]}" 2>/dev/null | awk '
      /^[^ \t]/ {
        line = $0
        obj = line
        sub(/:.*/, "", obj)
        if (line ~ /: deps not found/) { print "N\t" obj; next }
        if (line ~ /\(STALE\)/) print "S\t" obj
        next
      }
      /^    / { p = $0; sub(/^    /, "", p); print "P\t" obj "\t" p }
    '
  } >"$tmp/records" || {
    rm -rf "$tmp"
    printf 'cannot read the Ninja dependency log for %s\n' "$archive"
    return 0
  }

  {
    printf '%s\n' "$archive"
    printf '%s\n' "${objs[@]}"
    awk -F'\t' '$1 == "P" { print $3 }' "$tmp/records"
  } | LC_ALL=C sort -u >"$tmp/paths"

  # One stat for the whole archive: objects, prerequisites and the archive itself. Nanosecond
  # mtimes, C locale so the decimal separator is a dot.
  ( cd "$RUNTIME_BUILD" && LC_ALL=C xargs -d '\n' -r stat -c $'%.9Y\t%n' -- <"$tmp/paths" >"$tmp/mtimes" 2>/dev/null ) || true

  LC_ALL=C awk -F'\t' -v archive="$archive" '
    # Exact `sec.nsec` comparison: awk doubles cannot represent 1.7e9 with nanosecond digits, so
    # the integer and fractional parts are compared separately (each is exactly representable).
    function newer(a, b,   ai, af, bi, bf) {
      split(a, ai, "."); split(b, bi, ".")
      if (ai[1] + 0 != bi[1] + 0) return ai[1] + 0 > bi[1] + 0
      af = ai[2]; bf = bi[2]
      while (length(af) < 9) af = af "0"
      while (length(bf) < 9) bf = bf "0"
      return substr(af, 1, 9) + 0 > substr(bf, 1, 9) + 0
    }
    FNR == NR { if (NF >= 2) mt[$2] = $1; next }
    $1 == "O" { if (!($2 in seen)) { seen[$2] = 1; obj[++n] = $2 } ; next }
    $1 == "P" { pre[$2] = pre[$2] $3 "\n"; cnt[$2]++; next }
    $1 == "N" { nodeps[$2] = 1; next }
    $1 == "S" { staledeps[$2] = 1; next }
    END {
      if (!(archive in mt)) { print "archive " archive " is missing"; exit }
      for (i = 1; i <= n; i++) {
        o = obj[i]
        if (!(o in mt)) { print o " is missing (no object file)"; continue }
        if (newer(mt[o], mt[archive])) print o " is newer than " archive " (link pending)"
        if (o in nodeps) { print o " has no recorded compiler dependencies"; continue }
        if (o in staledeps) { print o " has stale recorded compiler dependencies"; continue }
        if (cnt[o] < 1) { print o " has an empty compiler dependency list"; continue }
        k = pre[o]
        sub(/\n$/, "", k)
        m = split(k, ps, "\n")
        for (j = 1; j <= m; j++) {
          p = ps[j]
          if (p == "") continue
          if (!(p in mt)) { print o ": prerequisite " p " is missing"; continue }
          if (newer(mt[p], mt[o])) print o ": prerequisite " p " is newer than the object"
        }
      }
    }
  ' "$tmp/mtimes" "$tmp/records"

  rm -rf "$tmp"
  trap - RETURN
}

# Every reason either archive needs a rebuild; empty when both are clean.
runtime_input_stale() {
  local archive
  for archive in "${RUNTIME_ARCHIVE_NAMES[@]}"; do
    runtime_archive_stale "$archive"
  done
  return 0
}

runtime_input_fingerprint() {
  local f
  while IFS= read -r f; do printf '%s\n' "${f#"$RT"/}"; done < <(runtime_input_files) \
    | LC_ALL=C sort | sha256sum | cut -d' ' -f1
}

runtime_inputs_recorded_fingerprint() {
  [[ -f "$INPUT_FP_FILE" ]] && head -n1 "$INPUT_FP_FILE" || true
}

# Sets RUNTIME_INPUT_FP / RUNTIME_INPUT_STALE / RUNTIME_INPUT_STALE_REASON. RUNTIME_INPUT_STALE
# is empty exactly when no rebuild is required. A successful Ninja no-op (every object newer than
# its compiler inputs, archive newer than its objects) is accepted: no timestamp is invented.
runtime_inputs_verdict() {
  local recorded set_note
  RUNTIME_INPUT_FP="$(runtime_input_fingerprint)"
  RUNTIME_INPUT_STALE="$(runtime_input_stale)"
  recorded="$(runtime_inputs_recorded_fingerprint)"
  RUNTIME_INPUT_STALE_REASON=""
  if [[ -n "$RUNTIME_INPUT_STALE" ]]; then
    RUNTIME_INPUT_STALE_REASON="a compiler input needs a rebuild (checked against Ninja's dependency graph)"
  fi
  if [[ "$RUNTIME_INPUT_FP" != "$recorded" ]]; then
    set_note="the input set changed since the archives were verified (recorded ${recorded:-none}, now $RUNTIME_INPUT_FP)"
    if [[ -n "$RUNTIME_INPUT_STALE_REASON" ]]; then
      RUNTIME_INPUT_STALE_REASON="$RUNTIME_INPUT_STALE_REASON; $set_note"
    else
      RUNTIME_INPUT_STALE_REASON="$set_note"
    fi
    RUNTIME_INPUT_STALE+="${RUNTIME_INPUT_STALE:+
}(input set ${recorded:-none} -> $RUNTIME_INPUT_FP; a file was added, removed or renamed)"
  fi
}

# Read-only diagnostic (no lock, no write to the archive/install directory): the same functions
# the build path uses, so a verdict the diagnostic prints is one the build acts on.
check_runtime_inputs() {
  local archive f n=0 recorded
  for archive in "${RUNTIME_ARCHIVE_NAMES[@]}"; do
    if [[ ! -f "$RUNTIME_BUILD/$archive" ]]; then
      echo "missing archive: $RUNTIME_BUILD/$archive" >&2
      exit 2
    fi
  done
  runtime_inputs_verdict
  while IFS= read -r f; do n=$((n + 1)); done < <(runtime_input_files)
  recorded="$(runtime_inputs_recorded_fingerprint)"
  printf 'runtime build: %s\n' "$RUNTIME_BUILD"
  printf 'runtime inputs: %d named file(s)\n' "$n"
  local -a objs=()
  for archive in "${RUNTIME_ARCHIVE_NAMES[@]}"; do
    mapfile -t objs < <(runtime_archive_objects "$archive")
    if ((${#objs[@]} == 0)); then
      printf '   %s: 0 object(s) (the Ninja build graph names none)\n' "$archive"
      continue
    fi
    printf '   %s: %d object(s), %d dependency group(s)\n' "$archive" "${#objs[@]}" \
      "$(ninja -C "$RUNTIME_BUILD" -t deps "${objs[@]}" 2>/dev/null | grep -c '^[^ 	].*: ' || true)"
  done
  echo "archives:"
  stat -c '   %n  %s bytes  mtime %y' "$RUNTIME_BUILD/libnxrt.a" "$RUNTIME_BUILD/libnxrt_gfx.a"
  printf 'input set fingerprint: %s (recorded: %s)\n' "$RUNTIME_INPUT_FP" "${recorded:-none}"
  if [[ -n "$RUNTIME_INPUT_STALE" ]]; then
    printf 'stale: %s\n' "$RUNTIME_INPUT_STALE_REASON"
    printf '%s\n' "$RUNTIME_INPUT_STALE" | sed 's/^/   /'
    echo "verdict: stale (a rebuild is required)"
    exit 1
  fi
  echo "verdict: fresh (every object is newer than its recorded compiler inputs and both archives are newer than their objects; the input set matches)"
  exit 0
}
