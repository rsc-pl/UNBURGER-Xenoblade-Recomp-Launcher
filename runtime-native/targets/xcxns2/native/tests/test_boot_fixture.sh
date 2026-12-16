#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Synthetic builder fixture for the Xenoblade X native boot builder.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_TESTS="$(cd "$HERE/../../../shared/tests" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$SHARED_TESTS/builder_contract.py" xcxns2
