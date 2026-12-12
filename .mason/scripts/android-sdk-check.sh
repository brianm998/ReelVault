#!/usr/bin/env bash
# Preflight for suites that configure the :android Gradle project: report a node with no Android
# SDK by name, instead of Gradle's "SDK location not found" deep in configuration.
# Accepts the first of $ANDROID_HOME, $ANDROID_SDK_ROOT, or sdk.dir in ./local.properties or
# ./android/local.properties that is an existing directory, else an existing $HOME/Library/Android/sdk
# or $HOME/Android/Sdk (which is then written to ./local.properties as sdk.dir).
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

# Default install locations the repo's own tooling uses. Gradle does not find these by itself, so
# record the one found as sdk.dir in ./local.properties (gitignored) unless it already has one.
for sdk in "${HOME:-/nonexistent}/Library/Android/sdk" "${HOME:-/nonexistent}/Android/Sdk"; do
  if [ -d "$sdk" ]; then
    if [ -z "$(sdk_dir local.properties)" ]; then
      esc=$(printf '%s' "$sdk" | sed 's/[\\:=#!]/\\&/g')
      [ -s local.properties ] && [ -n "$(tail -c1 local.properties)" ] && echo >> local.properties
      echo "sdk.dir=$esc" >> local.properties
    fi
    echo "ANDROID-SDK-OK $sdk"
    exit 0
  fi
done

echo "ANDROID-SDK-MISSING: no Android SDK on this node (set ANDROID_HOME or sdk.dir); kotlin-build cannot configure Gradle"
exit 1
