#!/usr/bin/env bash
# Build the macOS app with SwiftPM into a scratch path shared across task worktrees.
set -euo pipefail
ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"
# shellcheck source=xcode-cache.sh
. "$ROOT/.mason/scripts/xcode-cache.sh"

SCRATCH=$(shared_dir macos-spm macos/Package.resolved 2>/dev/null) || SCRATCH=""
if [ -n "$SCRATCH" ] && acquire_lock "$SCRATCH"; then
  swift build --package-path macos --scratch-path "$SCRATCH"
else
  echo "xcode cache unavailable or busy: building into macos/.build"
  swift build --package-path macos
fi
echo MACOS-BUILD-OK
