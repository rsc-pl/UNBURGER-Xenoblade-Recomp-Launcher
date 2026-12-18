#!/usr/bin/env bash
# Acquire the pinned public fixtures used by the external acceptance suite.
#
# The download directory must live outside the public source tree. Set it with
# --dest or XC2_TEST_FIXTURES; without either it defaults to the launcher's user
# data directory. Every file is verified against scripts/test-fixtures.lock.json;
# a mismatch deletes the file and exits non-zero.
#
# Usage:
#   scripts/prepare-test-fixtures.sh --dest "$TASK_ROOT/xc2-fixtures"
#   scripts/prepare-test-fixtures.sh --dest "$TASK_ROOT/xc2-fixtures" upstream-package unburger-switch2
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." >/dev/null 2>&1 && pwd -P)"
LOCK="$ROOT/scripts/test-fixtures.lock.json"
DEST="${XC2_TEST_FIXTURES:-$HOME/.local/share/xenoblade-launcher/test-fixtures}"

want=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --dest) DEST="$2"; shift 2 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) want+=("$1"); shift ;;
  esac
done

if ! command -v curl >/dev/null 2>&1; then
  echo "error: curl is required to download fixtures" >&2
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "error: python3 is required to read the fixture lock" >&2
  exit 1
fi

mkdir -p "$DEST"

# Emit one tab-separated record per requested fixture: id, url, file, sha256, sha512.
records="$(
  python3 - "$LOCK" "${want[@]}" <<'PY'
import json, sys
lock = json.load(open(sys.argv[1]))
requested = set(sys.argv[2:])
want = {f["id"] for f in lock["fixtures"]} if not requested or "all" in requested else requested
for f in lock["fixtures"]:
    if f["id"] in want:
        print("\t".join([f["id"], f["url"], f["file"], f.get("sha256") or "-", f.get("sha512") or "-"]))
PY
)"
if [ -z "$records" ]; then
  echo "error: no matching fixture id in $LOCK" >&2
  exit 1
fi

fail=0
while IFS=$'\t' read -r id url file sha256 sha512; do
  [ -n "$id" ] || continue
  out="$DEST/$file"
  mkdir -p "$(dirname "$out")"
  if [ -f "$out" ]; then
    ok=1
    if [ "$sha256" != "-" ]; then
      actual="$(sha256sum "$out" | awk '{print $1}')"
      [ "$actual" = "$sha256" ] || ok=0
    fi
    if [ "$sha512" != "-" ]; then
      actual="$(sha512sum "$out" | awk '{print $1}')"
      [ "$actual" = "$sha512" ] || ok=0
    fi
    if [ "$ok" = 1 ]; then
      echo "ok (cached): $out"
      continue
    fi
    echo "stale checksum, re-downloading: $out" >&2
    rm -f "$out"
  fi
  echo "download: $id -> $out"
  if ! curl -fL --retry 3 --retry-delay 2 --connect-timeout 20 -o "$out.part" "$url"; then
    echo "error: download failed for $id ($url)" >&2
    rm -f "$out.part"
    fail=1
    continue
  fi
  mv "$out.part" "$out"
  if [ "$sha256" != "-" ]; then
    actual="$(sha256sum "$out" | awk '{print $1}')"
    if [ "$actual" != "$sha256" ]; then
      echo "error: SHA-256 mismatch for $id: expected $sha256, got $actual" >&2
      rm -f "$out"
      fail=1
      continue
    fi
  fi
  if [ "$sha512" != "-" ]; then
    actual="$(sha512sum "$out" | awk '{print $1}')"
    if [ "$actual" != "$sha512" ]; then
      echo "error: SHA-512 mismatch for $id: expected $sha512, got $actual" >&2
      rm -f "$out"
      fail=1
      continue
    fi
  fi
  echo "ok: $out"
done <<< "$records"

if [ "$fail" -ne 0 ]; then
  echo "error: one or more fixtures could not be provisioned" >&2
  exit 1
fi

cat <<EOF
Fixture root: $DEST
The external acceptance suite reads:
  XC2_UNBURGER_ASSETS=$DEST/unburger
  XC2_UNBURGER_ZIP=$DEST/unburger/Xenoblade-2-Unburger-Switch2-0-9-4.zip
  XC2_VOICE_ZIP=$DEST/unburger/Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-4-.zip
  XC2_PACKAGE_ZIP=$DEST/upstream/XC2-package-dist-0.4.0.zip
  XC2_PACKAGE_SUMS=$DEST/upstream/SHA256SUMS.txt
  XC2_GE_ARCHIVE=$DEST/proton/GE-Proton11-17-x86_64.tar.gz
  XC2_GE_CHECKSUM=$DEST/proton/GE-Proton11-17-x86_64.sha512sum
EOF
