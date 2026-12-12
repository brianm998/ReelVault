# 2264: Android SDK preflight falls back to default install locations

Status: DECIDED

## Context
Tasks #2554 / #2542: kotlin-build on node marmot stopped at ANDROID-SDK-MISSING. The preflight
honoured only $ANDROID_HOME, $ANDROID_SDK_ROOT and sdk.dir, not the default locations the repo's
own tooling uses ($HOME/Library/Android/sdk, $HOME/Android/Sdk).

## Decision
When none of those names an existing directory, `.mason/scripts/android-sdk-check.sh` accepts an
existing default directory and writes it as sdk.dir into the gitignored ./local.properties (only if
that file has no sdk.dir), because Gradle does not find the default path itself. Explicit settings
still win; with no SDK anywhere the script still prints ANDROID-SDK-MISSING and exits 1.

## Rejected
- Installing an SDK on every node: nothing in the repo can verify it.
- Putting the SDK path in the suite command: needs an eval of script output.

## Not verified
The marmot run: it needs the SDK installed there (owner action) and the lint jars downloaded once
(decision 1424). A .mason change takes effect only once on develop.
