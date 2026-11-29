#!/bin/bash
# Run ./gradlew for the kotlin-build / kotlin-test suites.
#
# AGP needs an Android SDK location (ANDROID_HOME or sdk.dir in local.properties).
# masond on garth gets ANDROID_HOME from its launchd plist, but remote runner nodes
# (e.g. marmot) may start without it even though the SDK is installed at the same
# standard path. Fall back to that path so the build doesn't fail with
# "SDK location not found".
if [ -z "${ANDROID_HOME:-}" ] && [ -z "${ANDROID_SDK_ROOT:-}" ]; then
  for dir in "$HOME/Library/Android/sdk" "/Users/brian/Library/Android/sdk" "$HOME/Android/Sdk"; do
    if [ -d "$dir" ]; then
      export ANDROID_HOME="$dir"
      break
    fi
  done
  if [ -n "${ANDROID_HOME:-}" ]; then
    echo "gradle.sh: ANDROID_HOME unset; using $ANDROID_HOME"
  else
    echo "gradle.sh: ANDROID_HOME unset and no Android SDK found (HOME=$HOME)"
  fi
fi
exec ./gradlew "$@"
