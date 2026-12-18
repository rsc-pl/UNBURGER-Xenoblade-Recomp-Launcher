#!/usr/bin/env bash
# Canonical acceptance runner.
#
# Runs the hermetic Rust suite and then every mandatory external integration target with its
# feature enabled and its pinned fixture supplied. Each external target must report at least the
# expected number of cases and zero failures; a feature-disabled zero-case binary is rejected.
# Missing fixtures produce an actionable error and a non-zero exit, never a printed skip.
#
# Usage:
#   scripts/prepare-test-fixtures.sh --dest "$TASK_ROOT/xc2-fixtures"
#   XC2_TEST_FIXTURES="$TASK_ROOT/xc2-fixtures" scripts/run-acceptance.sh
#
# Optional retail probes need a game dump and a disposable test install containing a copy of the
# ExeFS. --retail writes mods, config and patched ExeFS there; never point it at a normal install.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." >/dev/null 2>&1 && pwd -P)"
LAUNCHER="$ROOT/launcher"
FIXTURES="${XC2_TEST_FIXTURES:-$HOME/.local/share/xenoblade-launcher/test-fixtures}"
LOG_DIR="${XC2_ACCEPTANCE_LOGS:-$HOME/.local/state/xenoblade-launcher/acceptance-logs}"
RETAIL=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --retail) RETAIL=1; shift ;;
    --fixtures) FIXTURES="$2"; shift 2 ;;
    --logs) LOG_DIR="$2"; shift 2 ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) echo "error: unknown argument $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$LOG_DIR"
FAILED=0

say() { printf '\n== %s ==\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILED=1; }

# Run a cargo target and require zero failures plus at least `min` executed cases.
run_cases() {
  local label="$1" min="$2"
  shift 2
  local log="$LOG_DIR/${label}.log"
  say "$label (min $min cases)"
  local rc=0
  set +e
  "$@" >"$log" 2>&1
  rc=$?
  set -e
  local passed failed ignored
  passed=$(grep -oE '[0-9]+ passed' "$log" | awk '{s+=$1} END {print s+0}')
  failed=$(grep -oE '[0-9]+ failed' "$log" | awk '{s+=$1} END {print s+0}')
  ignored=$(grep -oE '[0-9]+ ignored' "$log" | awk '{s+=$1} END {print s+0}')
  printf 'result: rc=%s passed=%s failed=%s ignored=%s (log %s)\n' "$rc" "$passed" "$failed" "$ignored" "$log"
  if [ "$rc" -ne 0 ] || [ "$failed" -ne 0 ]; then
    fail "$label exited $rc with $failed failures"
    tail -n 30 "$log" >&2 || true
    return 0
  fi
  if [ "$passed" -lt "$min" ]; then
    fail "$label executed only $passed cases (expected at least $min); a feature-disabled or absent target is not a pass"
    return 0
  fi
  printf 'PASS: %s\n' "$label"
}

require_file() {
  local path="$1" what="$2"
  if [ ! -f "$path" ]; then
    fail "$what is missing at $path; run scripts/prepare-test-fixtures.sh"
    return 1
  fi
  return 0
}

require_env() {
  local name="$1" why="$2"
  if [ -z "${!name:-}" ]; then
    fail "$name is unset ($why)"
    return 1
  fi
  return 0
}

cd "$LAUNCHER"

# ---------------------------------------------------------------------------
# Hermetic gates
# ---------------------------------------------------------------------------
say "cargo fmt --check"
if ! cargo fmt --all -- --check >"$LOG_DIR/fmt.log" 2>&1; then fail "cargo fmt --check"; fi

say "cargo check"
if ! cargo check --workspace --all-targets --offline >"$LOG_DIR/check.log" 2>&1; then
  fail "cargo check"; tail -n 20 "$LOG_DIR/check.log" >&2 || true
fi

say "cargo clippy -D warnings"
if ! cargo clippy --workspace --all-targets --offline -- -D warnings >"$LOG_DIR/clippy.log" 2>&1; then
  fail "cargo clippy"; tail -n 20 "$LOG_DIR/clippy.log" >&2 || true
fi

say "cargo test --workspace (hermetic)"
if ! cargo test --workspace --offline >"$LOG_DIR/cargo-test.log" 2>&1; then
  fail "cargo test --workspace"; tail -n 30 "$LOG_DIR/cargo-test.log" >&2 || true
else
  printf 'hermetic: %s passed, %s failed\n' \
    "$(grep -oE '[0-9]+ passed' "$LOG_DIR/cargo-test.log" | awk '{s+=$1} END {print s+0}')" \
    "$(grep -oE '[0-9]+ failed' "$LOG_DIR/cargo-test.log" | awk '{s+=$1} END {print s+0}')"
fi

say "cargo build --release"
if ! cargo build --release --offline >"$LOG_DIR/release.log" 2>&1; then
  fail "cargo build --release"; tail -n 20 "$LOG_DIR/release.log" >&2 || true
fi

say "native runtime preparation (empty build directory)"
if ! "$ROOT/runtime-native/tests/native_runtime_prepare.sh" >"$LOG_DIR/native-prepare.log" 2>&1; then
  fail "native runtime preparation"; tail -n 40 "$LOG_DIR/native-prepare.log" >&2 || true
else
  tail -n 2 "$LOG_DIR/native-prepare.log"
fi

# ---------------------------------------------------------------------------
# Mandatory external integration
# ---------------------------------------------------------------------------
UPSTREAM_ZIP="$FIXTURES/upstream/XC2-package-dist-0.4.0.zip"
UPSTREAM_SUMS="$FIXTURES/upstream/SHA256SUMS.txt"
UNBURGER_DIR="$FIXTURES/unburger"
UNBURGER_ZIP="$UNBURGER_DIR/Xenoblade-2-Unburger-Switch2-0-9-4.zip"
VOICE_ZIP="$UNBURGER_DIR/Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-4-.zip"
GE_ARCHIVE="$FIXTURES/proton/GE-Proton11-17-x86_64.tar.gz"
GE_SUMS="$FIXTURES/proton/GE-Proton11-17-x86_64.sha512sum"

if require_file "$UPSTREAM_ZIP" "upstream package" &&
   require_file "$UPSTREAM_SUMS" "upstream SHA256SUMS" &&
   require_file "$UNBURGER_ZIP" "UNBURGER Switch 2 archive" &&
   require_file "$VOICE_ZIP" "voice pack" &&
   require_file "$FIXTURES/unburger/Xenoblade-2-Unburger-Switch1-0-9-4.zip" "UNBURGER Switch 1 archive" &&
   require_file "$GE_ARCHIVE" "GE-Proton archive" &&
   require_file "$GE_SUMS" "GE-Proton checksum"; then
  export XC2_PACKAGE_ZIP="$UPSTREAM_ZIP"
  export XC2_PACKAGE_SUMS="$UPSTREAM_SUMS"
  export XC2_PACKAGE_ROOT="$FIXTURES/upstream/root"
  export XC2_UNBURGER_ASSETS="$UNBURGER_DIR"
  export XC2_UNBURGER_ZIP="$UNBURGER_ZIP"
  export XC2_VOICE_ZIP="$VOICE_ZIP"
  export XC2_VOICE_ROOT="$FIXTURES/voice-install"
  export XC2_GE_ARCHIVE="$GE_ARCHIVE"
  export XC2_GE_CHECKSUM="$GE_SUMS"
  export XC2_GE_TEST_ROOT="$FIXTURES/ge-root"

  run_cases upstream-package 1 \
    cargo test -p launcher-core --features external-upstream --test upstream_package --offline -- --nocapture
  run_cases unburger-archives 7 \
    cargo test -p launcher-unburger --features external-archive --test real_assets --offline -- --nocapture
  run_cases unburger-live 2 \
    cargo test -p launcher-unburger --test real_unburger_archive --offline -- --ignored --nocapture
  run_cases voice-install 1 \
    cargo test -p launcher-core --test real_voice --offline -- --ignored --nocapture
  run_cases ge-proton-install 1 \
    cargo test -p launcher-core --test real_ge_proton --offline -- --ignored --nocapture
fi

# The prepared-install orchestration probe needs a managed venv that the upstream engine
# provisions. It is mandatory but requires an explicit isolated install.
if require_env XC2_ORCHESTRATION_INSTALL "a prepared upstream install with work/python-venv/bin/python"; then
  run_cases upstream-orchestration 2 \
    cargo test -p launcher-core --features external-upstream --test upstream_orchestration --offline -- --nocapture
fi

# The shader-harness bundle is built from the current public source by
# `shader-harness/build.sh`; its own manifest identifies it. The gate proves that the shipped
# translator installs, runs and refuses a payload that no longer matches its manifest.
if require_env XC2_HARNESS_ARCHIVE "the current-source harness bundle from shader-harness/build.sh"; then
  run_cases harness-archive 3 \
    cargo test -p launcher-core --features external-harness --test harness_archive --offline -- --nocapture
fi
if require_env XC2_TEST_HARNESS "a built spirv_harness executable"; then
  run_cases shader-harness-contract 5 \
    cargo test -p launcher-core --features external-harness --test shader_harness_contract --offline -- --nocapture
fi

# ---------------------------------------------------------------------------
# Optional retail-data probes
# ---------------------------------------------------------------------------
if [ "$RETAIL" -eq 1 ]; then
  say "optional retail-data probes"
  if require_env XB3_LIVE_INSTALL "an isolated install with the retail ExeFS" &&
     require_env XB3_LIVE_ZIP "the pinned XB3 archive" &&
     require_env XB3_LIVE_PAYLOAD "a payload root carrying tools/mods/exefs_patch.py"; then
    run_cases xb3-live 1 \
      cargo test -p launcher-unburger --test xb3_live --offline -- --ignored --nocapture
  fi
else
  printf '\nretail-data probes not run (pass --retail with XB3_LIVE_* and player archives to include them).\n'
fi

printf '\n'
if [ "$FAILED" -ne 0 ]; then
  printf 'ACCEPTANCE: FAILED\n' >&2
  exit 1
fi
printf 'ACCEPTANCE: PASSED (hermetic + mandatory external targets)\n'
