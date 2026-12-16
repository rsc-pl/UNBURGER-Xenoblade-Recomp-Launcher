#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The lifted-object identity and primary-marker precedence checks live in the shared build
# identity contract (full SHA-256 identities, canonical lifter inputs and conflicting markers).
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_TESTS="$(cd "$HERE/../../../shared/tests" && pwd)"
PYTHONDONTWRITEBYTECODE=1 bash "$SHARED_TESTS/test_build_identity.sh"
