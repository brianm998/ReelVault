# 1424: Run Android lint in MASON's kotlin-build suite (task 1443)

Status: DECIDED.

## Context

`android-ci.yml` runs `:android:lintDebug`; MASON's `kotlin-build` only compiled, so lint errors
landed and turned develop red (tasks 1423, 1435).

## Decision

`kotlin-build` runs `:android:lintDebug` after the compile tasks, behind the same SDK preflight.
The impact map and the test step's suite list need no change.

`kotlin-build` and `kotlin-test` say `remote = false`. Both configure `:android`, MASON picks a
node by Rust, Java or Swift only, and a node without an Android SDK (marmot) went red with
`ANDROID-SDK-MISSING`.

Lint severity stays as `android/build.gradle.kts` sets it. `MissingTranslation` is a warning
(decision 1418), so an untranslated string fails neither this suite nor GitHub CI. Task 1443's
exit test expects it to fail the suite; that holds only once the owed translations land and the
`warning += "MissingTranslation"` line is removed.

## Rejected

- Letting the Kotlin suites run on any node and installing an SDK on each: nothing in the
  repository can make that true or check it. Drop `remote = false` once every node has one.
- A separate `kotlin-lint` suite: it repeats `kotlin-build`'s impact entries and Gradle
  configuration.
- Making `MissingTranslation` an error again: develop would be red on the 40 untranslated keys.
- A lint baseline for those keys: it changes what 1418 decided, for CI as well as MASON.

## Not verified

`:android:lintDebug` did not run on the development Mac: `--offline` fails because the lint 31.5.2
jars are not cached. A node that runs `kotlin-build` must be able to download them once.
