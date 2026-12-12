#!/usr/bin/env bash
# Exit script for task 2555: kotlin-test with the Android SDK preflight.
if [ -n "${MASON_SKIP_COMPOSE:-}" ]; then
  echo "SKIP: MASON_SKIP_COMPOSE set"
  exit 0
fi
if ! command -v gradle >/dev/null 2>&1; then
  echo "SKIP: gradle missing"
  exit 0
fi
set -e
bash .mason/scripts/android-sdk-check.sh
./gradlew :shared:test :kotlin-desktop:test :android:testDebugUnitTest --no-daemon
echo KOTLIN-TEST-OK
