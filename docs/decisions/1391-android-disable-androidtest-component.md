# 1391: Disable the Android androidTest component (task 1423)

Status: DECIDED.

## Context

The GitHub "Android / compile check" job went red on develop. `lintDebug` builds lint models
for every component. The androidTest model resolves `project(":shared")`, a plain `kotlin("jvm")`
module, and fails with "Could not find jar for project :shared". `lint { checkDependencies = false }`
already covers the main variant but not the androidTest model.

## Decision

`android/build.gradle.kts` sets `androidComponents.beforeVariants { enableAndroidTest = false }`.
The module has no androidTest sources, so nothing is lost. The tasks are never created, so the
failing lint model is never generated.

## Not verified

- `lintDebug` was not run locally or in MASON. The MASON `kotlin-build` suite only runs
  `:android:compileDebugKotlin`.
- The unit-test lint model may also resolve `:shared`. The CI log stopped at the androidTest
  failure. If the first Android CI run after landing fails again with "Could not find jar for
  project :shared", also turn off the unit-test component, or set the lint options that skip
  test sources.

## Not part of this change

MASON's `kotlin-build` suite went red on runner node marmot with "SDK location not found":
the runner starts Gradle without `ANDROID_HOME`. The pipeline runs the base branch's `.mason/`
definition, so a fix on this branch could not take effect. That fix needs its own task.
