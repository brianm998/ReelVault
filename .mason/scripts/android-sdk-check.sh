#!/usr/bin/env bash
# Preflight for suites that configure the :android Gradle project: report a node with no Android
# SDK by name, instead of Gradle's "SDK location not found" deep in configuration.
# Accepts the first of $ANDROID_HOME, $ANDROID_SDK_ROOT, or sdk.dir in ./local.properties or
# ./android/local.properties that is an existing directory.
set -u

# The sdk.dir value in a properties file, with `\x` escapes undone; empty if there is none.
sdk_dir() {
  [ -f "$1" ] || return 0
  sed -n 's/^[[:space:]]*sdk\.dir[[:space:]]*[=:][[:space:]]*//p' "$1" |
    tail -n 1 | tr -d '\r' | sed 's/[[:space:]]*$//; s/\\\(.\)/\1/g'
}

for sdk in \
  "${ANDROID_HOME:-}" \
  "${ANDROID_SDK_ROOT:-}" \
  "$(sdk_dir local.properties)" \
  "$(sdk_dir android/local.properties)"; do
  if [ -n "$sdk" ] && [ -d "$sdk" ]; then
    echo "ANDROID-SDK-OK $sdk"
    exit 0
  fi
done

echo "ANDROID-SDK-MISSING: no Android SDK on this node (set ANDROID_HOME or sdk.dir); kotlin-build cannot configure Gradle"
exit 1
