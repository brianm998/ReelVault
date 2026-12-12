# 2270: Gradle finds the Android SDK in its default install location

Status: DECIDED

## Context
Task #2555: kotlin-test was red at 166fda5 with "SDK location not found". Only kotlin-build ran
`.mason/scripts/android-sdk-check.sh`, which writes sdk.dir to local.properties (decision 2264).
A first fix that added the preflight to the kotlin-test command in `.mason/mason.toml` stayed red
twice: the pipeline runs the suite definitions from the base branch, so a `.mason` edit cannot
change how its own task is tested.

## Decision
`settings.gradle.kts` does the preflight's fallback itself. When local.properties has no sdk.dir
and neither $ANDROID_HOME nor $ANDROID_SDK_ROOT names a directory, it writes the first existing
default location ($HOME/Library/Android/sdk, $HOME/Android/Sdk, the Windows default) as sdk.dir to
the root local.properties (gitignored). An existing sdk.dir is never changed, so it is idempotent.
Every Gradle entry point (both suites, CI, a fresh clone) gets it. The kotlin-test suite also runs
the shell preflight, so a node with no SDK at all is reported as ANDROID-SDK-MISSING once that
`.mason` change is on develop.

## Rejected
- Only the `.mason/mason.toml` change: does not take effect for the task that makes it.
- Editing a worktree's local.properties by hand or per-task setup: not repeatable on nodes.
