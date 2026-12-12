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

rootProject.name = "reelvault"
// shared is a composite build so each client's Kotlin plugin classpath stays
// isolated — avoids kotlin-jvm vs kotlin-android classpath conflicts.
includeBuild("shared")
include(":kotlin-desktop")
include(":android")

// Android SDK location. AGP only reads sdk.dir from local.properties or $ANDROID_HOME /
// $ANDROID_SDK_ROOT; it does not look in the default install locations. A fresh checkout (a CI
// node's task worktree, a new clone) has no local.properties, so configuration of :android fails
// with "SDK location not found". When neither is set, record the first existing default location
// as sdk.dir in the root local.properties (gitignored), as .mason/scripts/android-sdk-check.sh
// does. Idempotent: an existing sdk.dir is never touched. Decision 2270.
run {
    val localProps = file("local.properties")
    val sdkDirRegex = Regex("""^\s*sdk\.dir\s*[=:]""")
    val hasSdkDir = localProps.isFile && localProps.readLines().any { sdkDirRegex.containsMatchIn(it) }
    val envSdk = listOf("ANDROID_HOME", "ANDROID_SDK_ROOT")
        .mapNotNull { System.getenv(it) }
        .any { it.isNotBlank() && File(it).isDirectory }
    if (!hasSdkDir && !envSdk) {
        val home = System.getProperty("user.home")
        val sdk = listOf("$home/Library/Android/sdk", "$home/Android/Sdk", "$home/AppData/Local/Android/Sdk")
            .map(::File)
            .firstOrNull { it.isDirectory }
        if (sdk != null) {
            val escaped = sdk.absolutePath.replace("\\", "\\\\").replace(":", "\\:").replace("=", "\\=")
            val prefix = if (localProps.isFile && localProps.length() > 0 &&
                !localProps.readText().endsWith("\n")) "\n" else ""
            localProps.appendText("${prefix}sdk.dir=$escaped\n")
            println("Android SDK: recorded sdk.dir=${sdk.absolutePath} in local.properties")
        }
    }
}
