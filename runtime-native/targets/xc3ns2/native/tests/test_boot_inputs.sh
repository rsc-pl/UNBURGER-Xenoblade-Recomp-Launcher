#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Read-only diagnostic contract for the XB3 native boot builder.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_TESTS="$(cd "$HERE/../../../shared/tests" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$SHARED_TESTS/diagnostic_contract.py" xc3ns2
