#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the bounded ELF and PE/COFF identity regression tests.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$HERE/test_elf_identity.py"
