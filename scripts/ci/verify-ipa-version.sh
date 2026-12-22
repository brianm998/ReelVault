#!/usr/bin/env bash
# Fail unless the app inside an .ipa carries the expected build number and version.
# Usage: verify-ipa-version.sh <ipa> <build> <version>
# Needs plutil (macOS). Used by .github/workflows/ios-testflight.yml.
set -euo pipefail

fail() { echo "::error::$*" >&2; exit 1; }

[[ $# -eq 3 ]] || fail "usage: $0 <ipa> <build> <version>"
IPA="$1"; WANT_BUILD="$2"; WANT_VERSION="$3"
[[ -n "$WANT_BUILD" && -n "$WANT_VERSION" ]] || fail "expected build and version must not be empty"
[[ -f "$IPA" ]] || fail "no .ipa at '$IPA'"

# The app's own Info.plist, not one of a bundle or app nested inside it.
ENTRY=$(unzip -Z1 "$IPA" | grep -E '^Payload/[^/]+\.app/Info\.plist$') \
    || fail "no Payload/*.app/Info.plist in $IPA"

PLIST="$(mktemp)"; trap 'rm -f "$PLIST"' EXIT
unzip -p "$IPA" "$ENTRY" > "$PLIST"

read_key() {
    plutil -extract "$1" raw -o - "$PLIST" 2>/dev/null || fail "$1 is missing from $ENTRY"
}
BUILD=$(read_key CFBundleVersion)
VERSION=$(read_key CFBundleShortVersionString)

[[ "$BUILD" == "$WANT_BUILD" ]] \
    || fail "CFBundleVersion is '$BUILD', expected build number '$WANT_BUILD'"
[[ "$VERSION" == "$WANT_VERSION" ]] \
    || fail "CFBundleShortVersionString is '$VERSION', expected version '$WANT_VERSION'"
echo "IPA version OK: $VERSION ($BUILD)"
