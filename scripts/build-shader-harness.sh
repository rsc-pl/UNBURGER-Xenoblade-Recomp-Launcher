#!/usr/bin/env bash
# Build the self-contained shader harness from the pinned public sources.
# The default output is $XDG_CACHE_HOME/xenoblade-launcher/shader-harness/dist (or under $HOME/.cache);
# pass a directory to build.sh to choose another location.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." >/dev/null 2>&1 && pwd -P)"
exec "$ROOT/shader-harness/build.sh" "$@"
