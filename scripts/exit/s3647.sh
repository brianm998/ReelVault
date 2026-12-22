#!/usr/bin/env bash
# Exit script for task 3704: the TestFlight .ipa carries MASON's build number, and the
# workflow checks it before uploading.
set -eu
W=.github/workflows/ios-testflight.yml
bash scripts/ci/test-verify-ipa-version.sh
grep -qF 'CURRENT_PROJECT_VERSION="$REELVAULT_BUILD_NUMBER"' "$W" || { echo "FAIL: build number not passed"; exit 1; }
grep -qF 'MARKETING_VERSION="$REELVAULT_VERSION"' "$W" || { echo "FAIL: version not passed"; exit 1; }
verify=$(grep -n 'verify-ipa-version.sh' "$W" | head -1 | cut -d: -f1)
upload=$(grep -n 'name: Upload to TestFlight' "$W" | cut -d: -f1)
[ -n "$verify" ] && [ "$verify" -lt "$upload" ] || { echo "FAIL: no check before upload"; exit 1; }
echo "IPA-BUILD-NUMBER-OK"
