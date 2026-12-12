# 2270: kotlin-test runs the Android SDK preflight

Status: DECIDED

## Context
Task #2555: kotlin-test was red at 166fda5 with "SDK location not found". Only kotlin-build ran
`.mason/scripts/android-sdk-check.sh` (which writes sdk.dir to local.properties, decision 2264).

## Decision
kotlin-test runs the same preflight before Gradle, and `^ANDROID-SDK-MISSING` is in its fail_regex,
so a node without an SDK is reported by name.

## Rejected
- Editing a worktree's local.properties by hand or per-task setup: not repeatable on nodes.

## Not verified
A node run on marmot/mn (owner action: an SDK on the node). A .mason change takes effect only once
on develop (decision 2264).
