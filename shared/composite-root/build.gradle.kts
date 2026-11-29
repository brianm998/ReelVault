// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ReelVault Contributors

// Root of the `shared` included build; the library is ../build.gradle.kts (see
// ../settings.gradle.kts). These aliases keep `./gradlew :shared:<task>` working.
plugins {
    base
}

listOf("assemble", "build", "check", "clean").forEach { name ->
    tasks.named(name) { dependsOn(":shared:$name") }
}
listOf("compileKotlin", "test").forEach { name ->
    tasks.register(name) { dependsOn(":shared:$name") }
}
