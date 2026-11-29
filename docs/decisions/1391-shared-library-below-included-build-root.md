# 1391: Put the shared library below its included build's root (task 1423)

Status: DECIDED.

## Context

The GitHub "Android / compile check" job went red on develop: `lintDebug` failed with
"Could not find jar for project :shared".

The cause is in AGP 8.5.2. `CheckDependenciesLintModelArtifactHandler.handleJavaModule` builds
its lookup key as build path + project path. For the root project of the `shared` included build
that is `:shared` + `:` = `:shared:`, but the jar is keyed `:shared`. Every lint model that
includes `:shared` fails, main variant too. `lint { checkDependencies = false }` does not help,
and neither does disabling androidTest alone (an offline run then failed in
`generateDebugLintReportModel`).

## Decision

- `shared/settings.gradle.kts` puts the library at project `:shared` of the included build, still
  built from `shared/build.gradle.kts`. The key becomes `:shared:shared` on both sides.
- `shared/composite-root/` is the build's otherwise empty root (Gradle forbids two projects in one
  directory). It forwards `compileKotlin`, `test`, `assemble`, `build`, `check` and `clean`, so
  `./gradlew :shared:test` still works. Another `:shared:<task>` is now `:shared:shared:<task>`.
- androidTest stays disabled: the module has no androidTest sources.

## Rejected

- `include(":shared")` instead of the composite build: it gives up the classpath isolation that
  commit ab05224 introduced.
- Upgrading AGP: needs a newer plugin download and possibly a newer Gradle.

## Not verified

Offline on the development Mac, `generateDebugLintReportModel` and
`generateDebugUnitTestLintModel` pass. The `lintAnalyze*` tasks could not run (lint jars not
cached), so real lint findings are unknown. Check the first Android CI run after landing.

## Not part of this change

MASON's `kotlin-build` suite goes red on runner node marmot, which sees no Android SDK. The
pipeline runs the base branch's `.mason/` definition, so this branch cannot fix that.
