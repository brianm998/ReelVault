# 1440: a one-slot `gradle` resource for the Kotlin suites

Status: accepted (task 1457)

## Context

`kotlin-build` and `kotlin-test` both run `./gradlew` in the task worktree and both write
`shared/build`. They shared only the `compile` resource (count 3), so MASON could run them at the
same time. In task 1452, which changed only `android/`, `kotlin-build` failed at
`:shared:shared:compileJava` with "Unable to delete directory .../shared/build/classes/java/main
... New files were found". `shared/build` was created at 07:57:34 and shared test-results XML was
written at 07:57:39, consistent with `kotlin-test` running alongside. The same compile tasks passed
when run alone on the same code. The change was sent back to develop although it was correct.

## Decision

Declare `[resource.gradle] count = 1` in `.mason/mason.toml` and add `gradle = 1` to the `uses` of
`kotlin-build` and `kotlin-test`. Both keep `compile = 1`, so they still count against the compile
limit. Commands, parsers and `min_tests` are unchanged.

## Rejected

- One Gradle invocation for both suites: loses the separate pass/fail parsing and the `min_tests`
  count of each suite.
- A lock per worktree: MASON cannot express one in this file.

## Not verified

Whether a resource's count applies per node or per worktree. If it is per node, the Kotlin suites
run one at a time on a node across all tasks. That adds wait time but cannot corrupt
`shared/build`. Whether the failure is gone can only be seen in test-step runs after landing.
