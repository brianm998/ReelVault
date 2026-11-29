#!/bin/bash
# Fails if MASON's kotlin-build suite no longer runs the Android lint that android-ci.yml runs.
cd "$(dirname "$0")/../.." || exit 1
cmd=$(sed -n '/^\[suite\.kotlin-build\]$/,/^$/p' .mason/mason.toml | grep '^command')
if ! echo "$cmd" | grep -q ' :android:lintDebug '; then
  echo "kotlin-build does not run :android:lintDebug"; exit 1
fi
exit 0
