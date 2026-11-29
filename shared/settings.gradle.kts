// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

// The library must not be the root project of this included build: AGP 8.5.2
// lint then looks up its jar as ":shared:" while Gradle calls it ":shared"
// ("Could not find jar for project :shared"). So it lives at :shared:shared,
// still built from this directory.
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

plugins {
    id("org.gradle.toolchains.foojay-resolver-convention") version "0.8.0"
}

rootProject.name = "shared"
// Two projects cannot share a directory, so the (otherwise empty) root gets its own.
rootProject.projectDir = file("composite-root")

include(":shared")
project(":shared").projectDir = file(".")
