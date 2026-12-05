#!/usr/bin/env bash
# Fail when the version recorded in the various files disagrees with VERSION.
# Run from CI; fix with scripts/bump-version.sh <VERSION>.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EXPECTED="$(tr -d '[:space:]' < "$ROOT/VERSION")"
status=0

check() { # name actual
    if [[ "$2" != "$EXPECTED" ]]; then
        echo "MISMATCH: $1 is '$2', VERSION is '$EXPECTED'" >&2
        status=1
    fi
}

check core/Cargo.toml "$(perl -ne 'if(/^version = "([^"]+)"/){print $1;exit}' "$ROOT/core/Cargo.toml")"
check core/Cargo.lock "$(perl -ne 'if($a){/^version = "([^"]+)"/ and print $1;exit}$a=1 if /^name = "reelvault-core"$/' "$ROOT/core/Cargo.lock")"
check macos/ReelVault/Info.plist "$(perl -ne 'if($a){/<string>([^<]+)<\/string>/ and print $1;exit}$a=1 if /CFBundleShortVersionString/' "$ROOT/macos/ReelVault/Info.plist")"
check ios/project.yml "$(perl -ne 'if(/MARKETING_VERSION: "([^"]+)"/){print $1;exit}' "$ROOT/ios/project.yml")"
check macos/ReelVault/Utilities/AppVersion.swift "$(perl -ne 'if(/static let current\s*= "([^"]+)"/){print $1;exit}' "$ROOT/macos/ReelVault/Utilities/AppVersion.swift")"

if [[ $status -eq 0 ]]; then echo "All versions match $EXPECTED"; fi
exit $status
