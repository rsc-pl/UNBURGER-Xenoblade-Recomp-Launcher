#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Implementation matrix across all four titles: parallelism, invalidation and publication.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PYTHONDONTWRITEBYTECODE=1 python3 -B "$HERE/implementation_contract.py"
