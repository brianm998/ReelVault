#!/bin/bash
# Fails if MASON's kotlin-build suite no longer runs the Android lint that android-ci.yml runs,
# or if a Kotlin suite may be placed on a node, which need not have an Android SDK.
cd "$(dirname "$0")/../.." || exit 1
cmd=$(sed -n '/^\[suite\.kotlin-build\]$/,/^$/p' .mason/mason.toml | grep '^command')
if ! echo "$cmd" | grep -q ' :android:lintDebug '; then
  echo "kotlin-build does not run :android:lintDebug"; exit 1
fi
for suite in kotlin-build kotlin-test; do
  if ! sed -n "/^\[suite\.$suite\]\$/,/^\$/p" .mason/mason.toml | grep -q '^remote = false$'; then
    echo "$suite may run on a node without an Android SDK (needs remote = false)"; exit 1
  fi
done
exit 0
