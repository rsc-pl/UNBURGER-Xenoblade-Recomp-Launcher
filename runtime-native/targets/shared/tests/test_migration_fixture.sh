#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Migration fixture across the four titles: 25 module pairs, historical tree counts, complete and
# incomplete provenance, unchanged cycles and isolated unverified outputs.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$HERE/migration_contract.py"
