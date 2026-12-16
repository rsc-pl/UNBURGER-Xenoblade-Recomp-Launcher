#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Synthetic builder fixture for the XC2 native boot builder (first migration, unchanged cycles,
# exact compile/archive counts, header/compiler/flag/lifter/link changes, failures and relocation).
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_TESTS="$(cd "$HERE/../../../shared/tests" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$SHARED_TESTS/builder_contract.py" xc2ns2
